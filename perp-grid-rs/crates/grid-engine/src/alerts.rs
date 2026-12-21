use parking_lot::Mutex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tracing::{info, warn};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AlertConfig {
    pub telegram_bot_token: Option<String>,
    pub telegram_chat_id: Option<String>,
    /// Generic webhook URL (supports Feishu/Lark/Slack/Discord/custom JSON POST)
    pub webhook_url: Option<String>,
    /// Minimum cooldown seconds between identical alert keys
    #[serde(default = "default_cooldown")]
    pub dedup_cooldown_secs: u64,
}

fn default_cooldown() -> u64 {
    300
}

pub struct Alerter {
    cfg: AlertConfig,
    http: Client,
    last_sent: Mutex<HashMap<String, Instant>>,
}

const DEFAULT_TG_PREFS_PATH: &str =
    "/root/code/entropy/entropy-ledger/data/telegram_prefs.json";

/// Map grid alert dedup keys (`stopped:g1`, `drift:g2`, ...) to shared Telegram preference rule keys.
pub fn grid_alert_rule_key(alert_key: &str) -> &'static str {
    let prefix = alert_key.split(':').next().unwrap_or(alert_key);
    match prefix {
        "stopped" => "grid.stopped",
        "degraded" => "grid.degraded",
        "portfolio" => "grid.portfolio_risk",
        "drift" => "grid.position_drift",
        "hold" => "grid.holding_only",
        "healed" => "grid.self_healed",
        "trail" => "grid.trailing_shift",
        "unstuck" => "grid.unstuck_trim",
        "overlay" => "grid.overlay_signal",
        _ => "grid.other",
    }
}

/// Live-read shared Telegram notification preferences JSON (hot-reloaded, fail-open).
pub fn is_telegram_rule_enabled(rule_key: &str) -> bool {
    let path = std::env::var("ENTROPY_TG_PREFS_PATH")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_TG_PREFS_PATH.to_string());
    is_telegram_rule_enabled_at(std::path::Path::new(&path), rule_key)
}

pub fn is_telegram_rule_enabled_at(path: &std::path::Path, rule_key: &str) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return true;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return true;
    };
    if val.get("enabled").and_then(|v| v.as_bool()) == Some(false) {
        return false;
    }
    if let Some(rules) = val.get("rules").and_then(|v| v.as_object()) {
        if let Some(flag) = rules.get(rule_key).and_then(|v| v.as_bool()) {
            return flag;
        }
    }
    true
}

impl Alerter {
    pub fn new(cfg: AlertConfig) -> Self {
        let http = Client::builder()
            .timeout(Duration::from_secs(8))
            .build()
            .expect("alert client");
        Self {
            cfg,
            http,
            last_sent: Mutex::new(HashMap::new()),
        }
    }

    pub fn is_enabled(&self) -> bool {
        (self.cfg.telegram_bot_token.as_deref().map(|s| !s.is_empty()).unwrap_or(false)
            && self.cfg.telegram_chat_id.as_deref().map(|s| !s.is_empty()).unwrap_or(false))
            || self.cfg.webhook_url.as_deref().map(|s| !s.is_empty()).unwrap_or(false)
    }

    /// Synchronous test dispatch (bypasses dedup cooldown) so operator can verify Telegram/Webhook from UI.
    pub async fn send_test(&self, summary: &str) -> anyhow::Result<String> {
        if !self.is_enabled() {
            return Err(anyhow::anyhow!(
                "No alert channel configured yet — set GRID_TELEGRAM_BOT_TOKEN + GRID_TELEGRAM_CHAT_ID or GRID_ALERT_WEBHOOK_URL in .env"
            ));
        }
        let text = format!("[perp-grid-rs][TEST] 告警链路连通测试\n{summary}");
        let mut sent = Vec::new();
        if let (Some(tok), Some(chat)) = (
            self.cfg.telegram_bot_token.as_deref(),
            self.cfg.telegram_chat_id.as_deref(),
        ) {
            if !tok.is_empty() && !chat.is_empty() {
                let url = format!("https://api.telegram.org/bot{tok}/sendMessage");
                let resp = self
                    .http
                    .post(&url)
                    .json(&json!({"chat_id": chat, "text": text, "disable_web_page_preview": true}))
                    .send()
                    .await?;
                if !resp.status().is_success() {
                    return Err(anyhow::anyhow!("Telegram HTTP {}", resp.status()));
                }
                sent.push("telegram");
            }
        }
        if let Some(wh) = self.cfg.webhook_url.as_deref() {
            if !wh.is_empty() {
                let payload = json!({
                    "msg_type": "text",
                    "content": { "text": text },
                    "text": text,
                });
                let resp = self.http.post(wh).json(&payload).send().await?;
                if !resp.status().is_success() {
                    return Err(anyhow::anyhow!("Webhook HTTP {}", resp.status()));
                }
                sent.push("webhook");
            }
        }
        Ok(format!("Sent test alert via {}", sent.join(" + ")))
    }

    /// Fire-and-forget async alert with per-key rate-limiting so flapping APIs never spam.
    pub fn notify(&self, key: &str, severity: &str, title: &str, body: &str) {
        let rule_key = grid_alert_rule_key(key);
        let tg_allowed = is_telegram_rule_enabled(rule_key);
        let has_webhook = self.cfg.webhook_url.as_deref().map(|s| !s.is_empty()).unwrap_or(false);
        if !tg_allowed && !has_webhook {
            info!("(alert muted by prefs key={rule_key}) [{severity}] {title}");
            return;
        }

        let cooldown = Duration::from_secs(self.cfg.dedup_cooldown_secs.max(10));
        {
            let mut map = self.last_sent.lock();
            let now = Instant::now();
            if let Some(&prev) = map.get(key) {
                if now.duration_since(prev) < cooldown {
                    return;
                }
            }
            map.insert(key.to_string(), now);
        }

        let formatted = format!("[perp-grid-rs][{}] {}\n{}", severity.to_uppercase(), title, body);
        if !self.is_enabled() {
            info!("(alert local) {formatted}");
            return;
        }

        let http = self.http.clone();
        let tg_token = if tg_allowed { self.cfg.telegram_bot_token.clone() } else { None };
        let tg_chat = if tg_allowed { self.cfg.telegram_chat_id.clone() } else { None };
        let webhook = self.cfg.webhook_url.clone();

        tokio::spawn(async move {
            if let (Some(tok), Some(chat)) = (tg_token, tg_chat) {
                if !tok.is_empty() && !chat.is_empty() {
                    let url = format!("https://api.telegram.org/bot{tok}/sendMessage");
                    let res = http
                        .post(&url)
                        .json(&json!({
                            "chat_id": chat,
                            "text": formatted,
                            "disable_web_page_preview": true,
                        }))
                        .send()
                        .await;
                    if let Err(e) = res {
                        warn!("Telegram alert send failed: {e}");
                    }
                }
            }
            if let Some(wh) = webhook {
                if !wh.is_empty() {
                    // Compatible with Feishu/Lark (`msg_type=text`), Slack (`text`), Discord (`content`)
                    let payload = json!({
                        "msg_type": "text",
                        "content": { "text": formatted },
                        "text": formatted,
                    });
                    if let Err(e) = http.post(&wh).json(&payload).send().await {
                        warn!("Webhook alert send failed: {e}");
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_grid_alert_key_mapping_and_prefs() {
        assert_eq!(grid_alert_rule_key("stopped:g1"), "grid.stopped");
        assert_eq!(grid_alert_rule_key("degraded:g1"), "grid.degraded");
        assert_eq!(grid_alert_rule_key("portfolio:hl:g1"), "grid.portfolio_risk");
        assert_eq!(grid_alert_rule_key("drift:g1"), "grid.position_drift");
        assert_eq!(grid_alert_rule_key("hold:g1"), "grid.holding_only");
        assert_eq!(grid_alert_rule_key("healed:g1"), "grid.self_healed");
        assert_eq!(grid_alert_rule_key("trail:g1"), "grid.trailing_shift");
        assert_eq!(grid_alert_rule_key("unstuck:g1"), "grid.unstuck_trim");
        assert_eq!(grid_alert_rule_key("overlay:g1:protective"), "grid.overlay_signal");

        let tmp = std::env::temp_dir().join(format!(
            "entropy_grid_tg_prefs_{}.json",
            std::process::id()
        ));
        std::fs::write(
            &tmp,
            r#"{"enabled":true,"rules":{"grid.trailing_shift":false,"grid.stopped":true}}"#,
        )
        .unwrap();
        assert!(!is_telegram_rule_enabled_at(&tmp, "grid.trailing_shift"));
        assert!(is_telegram_rule_enabled_at(&tmp, "grid.stopped"));
        std::fs::write(&tmp, r#"{"enabled":false,"rules":{"grid.stopped":true}}"#).unwrap();
        assert!(!is_telegram_rule_enabled_at(&tmp, "grid.stopped"));
        let _ = std::fs::remove_file(&tmp);
    }
}
