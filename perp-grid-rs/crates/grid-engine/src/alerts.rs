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
        let tg_token = self.cfg.telegram_bot_token.clone();
        let tg_chat = self.cfg.telegram_chat_id.clone();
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
