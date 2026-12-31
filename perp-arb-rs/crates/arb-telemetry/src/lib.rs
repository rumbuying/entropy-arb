use arb_core::{now_us, Side, VenueId};
use parking_lot::{Mutex, RwLock};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::fs::{create_dir_all, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize)]
pub struct TradeLogRecord {
    pub ts_us: i64,
    pub symbol: String,
    pub maker_venue: VenueId,
    pub hedge_venue: VenueId,
    pub maker_side: Side,
    pub hedge_side: Side,
    pub qty: f64,
    pub maker_px: f64,
    pub hedge_px: Option<f64>,
    pub maker_fee_usd: f64,
    pub hedge_fee_usd: f64,
    pub gross_edge_bps: Option<f64>,
    pub net_edge_bps: Option<f64>,
    pub fill_recv_to_hedge_send_ms: f64,
    pub fill_to_hedge_ack_ms: f64,
    pub fill_to_hedge_done_ms: f64,
    pub hedge_ok: bool,
    pub hedge_err: Option<String>,
    /// Final realized total net PnL (USD) for closing trades (`realized_basis_net_usd + realized_funding_usd`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub realized_pnl_usd: Option<f64>,
    /// Cumulative accrued funding (USD) attributed to this closed position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub realized_funding_usd: Option<f64>,
    /// Round-trip net basis & fees PnL (USD) attributed to this closed position.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub realized_basis_net_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MarkoutLogRecord {
    pub ts_us: i64,
    pub symbol: String,
    pub maker_venue: VenueId,
    pub side: Side,
    pub qty: f64,
    pub fill_px: f64,
    pub hedge_mid_at_fill: f64,
    pub markout_1s_bps: Option<f64>,
    pub markout_5s_bps: Option<f64>,
    pub markout_30s_bps: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct EquityLogRecord {
    pub ts_us: i64,
    pub total_equity_usd: f64,
    pub delta_from_start_usd: f64,
    pub venues: HashMap<String, f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_total_equity_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vol_offset_usd: Option<f64>,
}

enum TelemetryMsg {
    Trade(TradeLogRecord),
    Markout(MarkoutLogRecord),
    Equity(EquityLogRecord),
}

#[derive(Debug, Clone)]
struct PendingMarkout {
    ts_us: i64,
    symbol: String,
    maker_venue: VenueId,
    side: Side,
    qty: f64,
    fill_px: f64,
    hedge_mid_at_fill: f64,
    m1s: Option<f64>,
    m5s: Option<f64>,
    m30s: Option<f64>,
}

#[derive(Debug, Default)]
pub struct MetricsCounters {
    pub maker_places: AtomicU64,
    pub maker_modifies: AtomicU64,
    pub maker_cancels: AtomicU64,
    pub maker_would_cross: AtomicU64,
    pub maker_fills: AtomicU64,
    pub hedge_sends: AtomicU64,
    pub hedge_ok: AtomicU64,
    pub hedge_fail: AtomicU64,
    pub toxic_defenses: AtomicU64,
    pub shadow_quotes: AtomicU64,
    pub halted: AtomicBool,
}

#[derive(Debug, Clone, Default)]
pub struct SideMarkoutEwma {
    pub ewma_bps: f64,
    pub last_ts_us: i64,
    pub samples: u64,
}

impl SideMarkoutEwma {
    pub fn update(&mut self, obs_bps: f64, ts_us: i64, idle_halflife_sec: f64) {
        if !obs_bps.is_finite() {
            return;
        }
        let clamped = obs_bps.clamp(-50.0, 50.0);
        if self.samples == 0 {
            self.ewma_bps = clamped;
            self.last_ts_us = ts_us;
            self.samples = 1;
            return;
        }
        let dt_sec = (ts_us - self.last_ts_us).max(0) as f64 / 1e6;
        let decay = if idle_halflife_sec > 0.0 {
            0.5f64.powf(dt_sec / idle_halflife_sec)
        } else {
            1.0
        };
        let decayed = self.ewma_bps * decay;
        let alpha = 0.35;
        self.ewma_bps = (1.0 - alpha) * decayed + alpha * clamped;
        self.last_ts_us = ts_us;
        self.samples += 1;
    }

    pub fn decayed_widen_bps(
        &self,
        now_ts_us: i64,
        scale: f64,
        cap_bps: f64,
        idle_halflife_sec: f64,
    ) -> f64 {
        if self.samples == 0 || scale <= 0.0 || cap_bps <= 0.0 {
            return 0.0;
        }
        let dt_sec = (now_ts_us - self.last_ts_us).max(0) as f64 / 1e6;
        let decay = if idle_halflife_sec > 0.0 {
            0.5f64.powf(dt_sec / idle_halflife_sec)
        } else {
            1.0
        };
        let eff = self.ewma_bps * decay;
        if eff < 0.0 {
            (-eff * scale).clamp(0.0, cap_bps)
        } else {
            0.0
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RiskHealthSnapshot {
    pub global_unhedged_exposure_usd: f64,
    pub max_global_exposure_usd: f64,
    pub top_unhedged_symbols: Vec<(String, f64)>,
    pub daily_pnl_usd: f64,
    pub daily_loss_limit_usd: f64,
    pub venue_circuits_open: Vec<String>,
    pub paused_symbols: Vec<(String, i64)>,
    pub updated_ts_us: i64,
}

pub struct Telemetry {
    writer_tx: mpsc::UnboundedSender<TelemetryMsg>,
    pub counters: Arc<MetricsCounters>,
    fill_to_hedge_ms: Mutex<VecDeque<f64>>,
    pending_markouts: Mutex<Vec<PendingMarkout>>,
    /// Per-symbol rolling 5s markouts (bps) for toxic-flow circuit breaker
    rolling_5s_markout: RwLock<HashMap<String, VecDeque<f64>>>,
    /// Portfolio-wide rolling 5s markouts (bps) across all Mode B symbols
    global_5s_markout: RwLock<VecDeque<f64>>,
    /// Per-(symbol, side) EWMA 1s markout with idle decay for asymmetric dynamic widening
    side_markouts: RwLock<HashMap<(String, Side), SideMarkoutEwma>>,
    /// Snapshot of custom gauges for Prometheus/health output
    gauges: RwLock<HashMap<String, f64>>,
    /// Detailed Level-4 halt reason + epoch-us timestamp (if halted)
    halt_info: RwLock<Option<(String, i64)>>,
    /// Latest live risk/exposure/breaker snapshot exposed on `/health`
    risk_snapshot: RwLock<RiskHealthSnapshot>,
    /// Optional read-only Mode A basis observer health summary exposed on `/health`
    basis_health: RwLock<Option<serde_json::Value>>,
    tg_client: Option<(reqwest::Client, String, String)>,
}

impl Telemetry {
    pub fn start(
        log_dir: &str,
        metrics_bind: &str,
        telegram_enabled: bool,
        mut shutdown: watch::Receiver<bool>,
    ) -> Arc<Self> {
        let dir = PathBuf::from(log_dir);
        let _ = create_dir_all(&dir);
        let (tx, mut rx) = mpsc::unbounded_channel::<TelemetryMsg>();

        // Dedicated non-blocking disk writer
        let dir_clone = dir.clone();
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                let (fname, line) = match msg {
                    TelemetryMsg::Trade(r) => ("trades.jsonl", serde_json::to_string(&r)),
                    TelemetryMsg::Markout(r) => ("markouts.jsonl", serde_json::to_string(&r)),
                    TelemetryMsg::Equity(r) => ("equity.jsonl", serde_json::to_string(&r)),
                };
                if let Ok(json_line) = line {
                    let path = dir_clone.join(fname);
                    if let Ok(mut fh) = OpenOptions::new().create(true).append(true).open(&path) {
                        let _ = writeln!(fh, "{json_line}");
                    }
                }
            }
        });

        let tg_client = if telegram_enabled {
            match (std::env::var("TG_BOT_TOKEN"), std::env::var("TG_CHAT_ID")) {
                (Ok(tok), Ok(chat)) if !tok.is_empty() && !chat.is_empty() => {
                    info!("[telemetry] Telegram notifier enabled");
                    Some((reqwest::Client::new(), tok, chat))
                }
                _ => {
                    warn!("[telemetry] telegram_enabled=true but TG_BOT_TOKEN/TG_CHAT_ID missing");
                    None
                }
            }
        } else {
            None
        };

        let tel = Arc::new(Self {
            writer_tx: tx,
            counters: Arc::new(MetricsCounters::default()),
            fill_to_hedge_ms: Mutex::new(VecDeque::with_capacity(512)),
            pending_markouts: Mutex::new(Vec::new()),
            rolling_5s_markout: RwLock::new(HashMap::new()),
            global_5s_markout: RwLock::new(VecDeque::with_capacity(32)),
            side_markouts: RwLock::new(HashMap::new()),
            gauges: RwLock::new(HashMap::new()),
            halt_info: RwLock::new(None),
            risk_snapshot: RwLock::new(RiskHealthSnapshot::default()),
            basis_health: RwLock::new(None),
            tg_client,
        });

        if !metrics_bind.trim().is_empty() {
            let bind_addr = metrics_bind.to_string();
            let tel_srv = Arc::clone(&tel);
            tokio::spawn(async move {
                match TcpListener::bind(&bind_addr).await {
                    Ok(listener) => {
                        info!("[telemetry] metrics/health HTTP listening on http://{}/metrics", bind_addr);
                        loop {
                            tokio::select! {
                                _ = shutdown.changed() => {
                                    if *shutdown.borrow() { break; }
                                }
                                Ok((mut sock, _)) = listener.accept() => {
                                    let t = Arc::clone(&tel_srv);
                                    tokio::spawn(async move {
                                        let mut buf = [0u8; 1024];
                                        let n = sock.read(&mut buf).await.unwrap_or(0);
                                        let req = String::from_utf8_lossy(&buf[..n]);
                                        let (ctype, body) = if req.starts_with("GET /health") {
                                            ("application/json", t.render_health_json())
                                        } else {
                                            ("text/plain; version=0.0.4", t.render_prometheus())
                                        };
                                        let resp = format!(
                                            "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                            body.len()
                                        );
                                        let _ = sock.write_all(resp.as_bytes()).await;
                                    });
                                }
                            }
                        }
                    }
                    Err(e) => warn!("[telemetry] bind {} failed: {}", bind_addr, e),
                }
            });
        }

        tel
    }

    pub fn record_trade(&self, rec: TradeLogRecord) {
        if rec.hedge_ok {
            let mut dq = self.fill_to_hedge_ms.lock();
            if dq.len() >= 500 {
                dq.pop_front();
            }
            dq.push_back(rec.fill_to_hedge_done_ms);
        }
        let _ = self.writer_tx.send(TelemetryMsg::Trade(rec));
    }

    pub fn record_equity(&self, rec: EquityLogRecord) {
        self.set_gauge("arb_total_equity_usd", rec.total_equity_usd);
        self.set_gauge("arb_pnl_delta_usd", rec.delta_from_start_usd);
        let _ = self.writer_tx.send(TelemetryMsg::Equity(rec));
    }

    pub fn register_markout(
        &self,
        symbol: String,
        maker_venue: VenueId,
        side: Side,
        qty: f64,
        fill_px: f64,
        hedge_mid_at_fill: f64,
    ) {
        if hedge_mid_at_fill <= 0.0 || fill_px <= 0.0 {
            return;
        }
        let mut p = self.pending_markouts.lock();
        if p.len() >= 512 {
            p.remove(0);
        }
        p.push(PendingMarkout {
            ts_us: now_us(),
            symbol,
            maker_venue,
            side,
            qty,
            fill_px,
            hedge_mid_at_fill,
            m1s: None,
            m5s: None,
            m30s: None,
        });
    }

    /// Called periodically (e.g. every 250ms) with a lookup closure for the symbol's current hedge mid.
    pub fn step_markouts<F>(&self, lookup_mid: F, idle_halflife_sec: f64)
    where
        F: Fn(&str) -> Option<f64>,
    {
        let now = now_us();
        let mut pending = self.pending_markouts.lock();
        let mut completed = Vec::new();
        let mut keep = Vec::with_capacity(pending.len());

        for mut item in pending.drain(..) {
            let age_ms = (now - item.ts_us) / 1000;
            if let Some(cur_mid) = lookup_mid(&item.symbol) {
                // Positive markout means market moved IN OUR FAVOR after our fill
                let raw_move_bps = (cur_mid / item.hedge_mid_at_fill - 1.0) * 1e4 * item.side.sign();
                if item.m1s.is_none() && age_ms >= 1000 {
                    item.m1s = Some(raw_move_bps);
                    self.side_markouts
                        .write()
                        .entry((item.symbol.clone(), item.side))
                        .or_default()
                        .update(raw_move_bps, now, idle_halflife_sec);
                }
                if item.m5s.is_none() && age_ms >= 5000 {
                    item.m5s = Some(raw_move_bps);
                    {
                        let mut map = self.rolling_5s_markout.write();
                        let dq = map.entry(item.symbol.clone()).or_insert_with(|| VecDeque::with_capacity(32));
                        if dq.len() >= 25 {
                            dq.pop_front();
                        }
                        dq.push_back(raw_move_bps);
                    }
                    {
                        let mut gdq = self.global_5s_markout.write();
                        if gdq.len() >= 25 {
                            gdq.pop_front();
                        }
                        gdq.push_back(raw_move_bps);
                    }
                }
                if item.m30s.is_none() && age_ms >= 30_000 {
                    item.m30s = Some(raw_move_bps);
                }
            }
            if item.m30s.is_some() || age_ms > 45_000 {
                completed.push(item);
            } else {
                keep.push(item);
            }
        }
        *pending = keep;
        drop(pending);

        for c in completed {
            let _ = self.writer_tx.send(TelemetryMsg::Markout(MarkoutLogRecord {
                ts_us: c.ts_us,
                symbol: c.symbol,
                maker_venue: c.maker_venue,
                side: c.side,
                qty: c.qty,
                fill_px: c.fill_px,
                hedge_mid_at_fill: c.hedge_mid_at_fill,
                markout_1s_bps: c.m1s,
                markout_5s_bps: c.m5s,
                markout_30s_bps: c.m30s,
            }));
        }
    }

    /// Independent per-side adaptive toxic widen `(bid_widen_bps, ask_widen_bps)` with idle decay.
    pub fn per_side_markout_widen(
        &self,
        symbol: &str,
        now_ts_us: i64,
        scale: f64,
        cap_bps: f64,
        idle_halflife_sec: f64,
    ) -> (f64, f64) {
        let map = self.side_markouts.read();
        let bid_w = map
            .get(&(symbol.to_string(), Side::Buy))
            .map(|e| e.decayed_widen_bps(now_ts_us, scale, cap_bps, idle_halflife_sec))
            .unwrap_or(0.0);
        let ask_w = map
            .get(&(symbol.to_string(), Side::Sell))
            .map(|e| e.decayed_widen_bps(now_ts_us, scale, cap_bps, idle_halflife_sec))
            .unwrap_or(0.0);
        (bid_w, ask_w)
    }

    pub fn rolling_5s_markout(&self, symbol: &str) -> (usize, f64) {
        let map = self.rolling_5s_markout.read();
        match map.get(symbol) {
            Some(dq) if !dq.is_empty() => {
                let sum: f64 = dq.iter().sum();
                (dq.len(), sum / dq.len() as f64)
            }
            _ => (0, 0.0),
        }
    }

    pub fn rolling_5s_markout_global(&self) -> (usize, f64) {
        let gdq = self.global_5s_markout.read();
        if gdq.is_empty() {
            return (0, 0.0);
        }
        let sum: f64 = gdq.iter().sum();
        (gdq.len(), sum / gdq.len() as f64)
    }

    pub fn latency_percentiles_ms(&self) -> (f64, f64, usize) {
        let dq = self.fill_to_hedge_ms.lock();
        if dq.is_empty() {
            return (0.0, 0.0, 0);
        }
        let mut v: Vec<f64> = dq.iter().copied().collect();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let n = v.len();
        let p50 = v[n / 2];
        let p95 = v[((n as f64 * 0.95) as usize).min(n - 1)];
        (p50, p95, n)
    }

    pub fn set_gauge(&self, name: &str, val: f64) {
        self.gauges.write().insert(name.to_string(), val);
    }

    /// Record a Level-4 halt reason + timestamp. Returns `true` on the first transition (`false -> true`).
    pub fn record_halt(&self, reason: String) -> bool {
        {
            let mut h = self.halt_info.write();
            if h.is_none() {
                *h = Some((reason, now_us()));
            }
        }
        !self.counters.halted.swap(true, Ordering::SeqCst)
    }

    pub fn update_risk_snapshot(&self, snap: RiskHealthSnapshot) {
        *self.risk_snapshot.write() = snap;
    }

    pub fn update_basis_health(&self, summary: serde_json::Value) {
        *self.basis_health.write() = Some(summary);
    }

    pub fn notify_telegram(&self, text: String) {
        self.notify_telegram_key("arb.general", text);
    }

    pub fn notify_telegram_key(&self, rule_key: &str, text: String) {
        if !is_telegram_rule_enabled(rule_key) {
            info!("[telemetry] TG muted by prefs for key={rule_key}");
            return;
        }
        if let Some((client, tok, chat)) = &self.tg_client {
            let client = client.clone();
            let url = format!("https://api.telegram.org/bot{tok}/sendMessage");
            let chat = chat.clone();
            tokio::spawn(async move {
                let _ = client
                    .post(url)
                    .json(&serde_json::json!({"chat_id": chat, "text": text, "disable_web_page_preview": true}))
                    .send()
                    .await;
            });
        }
    }

    pub fn render_prometheus(&self) -> String {
        let c = &self.counters;
        let (p50, p95, nlat) = self.latency_percentiles_ms();
        let mut out = String::with_capacity(1024);
        out.push_str(&format!("arb_maker_places_total {}\n", c.maker_places.load(Ordering::Relaxed)));
        out.push_str(&format!("arb_maker_modifies_total {}\n", c.maker_modifies.load(Ordering::Relaxed)));
        out.push_str(&format!("arb_maker_cancels_total {}\n", c.maker_cancels.load(Ordering::Relaxed)));
        out.push_str(&format!("arb_maker_would_cross_total {}\n", c.maker_would_cross.load(Ordering::Relaxed)));
        out.push_str(&format!("arb_maker_fills_total {}\n", c.maker_fills.load(Ordering::Relaxed)));
        out.push_str(&format!("arb_hedge_sends_total {}\n", c.hedge_sends.load(Ordering::Relaxed)));
        out.push_str(&format!("arb_hedge_ok_total {}\n", c.hedge_ok.load(Ordering::Relaxed)));
        out.push_str(&format!("arb_hedge_fail_total {}\n", c.hedge_fail.load(Ordering::Relaxed)));
        out.push_str(&format!("arb_toxic_defenses_total {}\n", c.toxic_defenses.load(Ordering::Relaxed)));
        out.push_str(&format!("arb_halted {}\n", if c.halted.load(Ordering::Relaxed) { 1 } else { 0 }));
        out.push_str(&format!("arb_fill_to_hedge_p50_ms {:.3}\n", p50));
        out.push_str(&format!("arb_fill_to_hedge_p95_ms {:.3}\n", p95));
        out.push_str(&format!("arb_fill_to_hedge_samples {}\n", nlat));
        for (k, v) in self.gauges.read().iter() {
            out.push_str(&format!("{k} {v:.6}\n"));
        }
        out
    }

    pub fn render_health_json(&self) -> String {
        let (p50, p95, nlat) = self.latency_percentiles_ms();
        let c = &self.counters;
        let (halt_reason, halt_ts_us) = match self.halt_info.read().as_ref() {
            Some((r, ts)) => (Some(r.clone()), Some(*ts)),
            None => (None, None),
        };
        let risk_snap = self.risk_snapshot.read().clone();
        let basis_health = self.basis_health.read().clone();
        serde_json::json!({
            "halted": c.halted.load(Ordering::Relaxed),
            "halt_reason": halt_reason,
            "halt_ts_us": halt_ts_us,
            "risk_snapshot": risk_snap,
            "basis_health": basis_health,
            "maker_places": c.maker_places.load(Ordering::Relaxed),
            "maker_modifies": c.maker_modifies.load(Ordering::Relaxed),
            "maker_fills": c.maker_fills.load(Ordering::Relaxed),
            "hedge_ok": c.hedge_ok.load(Ordering::Relaxed),
            "hedge_fail": c.hedge_fail.load(Ordering::Relaxed),
            "toxic_defenses": c.toxic_defenses.load(Ordering::Relaxed),
            "fill_to_hedge_p50_ms": p50,
            "fill_to_hedge_p95_ms": p95,
            "fill_to_hedge_samples": nlat,
            "gauges": *self.gauges.read(),
        })
        .to_string()
    }
}

pub const DEFAULT_TG_PREFS_PATH: &str =
    "/root/code/entropy/entropy-ledger/data/telegram_prefs.json";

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_telegram_prefs_filtering() {
        let missing = std::path::Path::new("/tmp/entropy_tg_prefs_nonexistent_arb.json");
        assert!(is_telegram_rule_enabled_at(missing, "arb.carry_open"));

        let tmp = std::env::temp_dir().join(format!(
            "entropy_arb_tg_prefs_{}.json",
            std::process::id()
        ));
        std::fs::write(
            &tmp,
            r#"{"enabled":true,"rules":{"arb.carry_open":false,"arb.carry_close":true}}"#,
        )
        .unwrap();
        assert!(!is_telegram_rule_enabled_at(&tmp, "arb.carry_open"));
        assert!(is_telegram_rule_enabled_at(&tmp, "arb.carry_close"));
        assert!(is_telegram_rule_enabled_at(&tmp, "arb.unknown_key"));

        std::fs::write(
            &tmp,
            r#"{"enabled":false,"rules":{"arb.carry_close":true}}"#,
        )
        .unwrap();
        assert!(!is_telegram_rule_enabled_at(&tmp, "arb.carry_close"));
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn test_per_side_markout_ewma_and_idle_decay() {
        let mut bid = SideMarkoutEwma::default();
        let ask = SideMarkoutEwma::default();

        // Toxic -10bp fill on Bid at t=0 -> 6.0bp widen at scale=0.6, Ask remains 0.0bp
        bid.update(-10.0, 0, 600.0);
        let w0 = bid.decayed_widen_bps(0, 0.6, 10.0, 600.0);
        assert!((w0 - 6.0).abs() < 1e-6);
        assert_eq!(ask.decayed_widen_bps(0, 0.6, 10.0, 600.0), 0.0);

        // After 1 idle half-life (600s) with no fills, Bid penalty decays by exactly 50% -> 3.0bp
        let w_half = bid.decayed_widen_bps(600_000_000, 0.6, 10.0, 600.0);
        assert!((w_half - 3.0).abs() < 1e-6);

        // Positive +8bp fill does not add widen
        let mut good = SideMarkoutEwma::default();
        good.update(8.0, 0, 600.0);
        assert_eq!(good.decayed_widen_bps(0, 0.6, 10.0, 600.0), 0.0);
    }

    #[tokio::test]
    async fn test_record_halt_and_risk_snapshot_in_health_json() {
        let (_tx, rx) = watch::channel(false);
        let tmp_dir = std::env::temp_dir().join(format!("arb_tel_halt_test_{}", std::process::id()));
        let tel = Telemetry::start(tmp_dir.to_str().unwrap(), "", false, rx);
        tel.update_risk_snapshot(RiskHealthSnapshot {
            global_unhedged_exposure_usd: 298.5,
            max_global_exposure_usd: 700.0,
            top_unhedged_symbols: vec![("CC".into(), 298.5)],
            daily_pnl_usd: -4.2,
            daily_loss_limit_usd: 35.0,
            venue_circuits_open: vec!["hl-main".into()],
            paused_symbols: vec![("ONDO".into(), 180)],
            updated_ts_us: 123456,
        });
        // First transition false -> true returns true; second call returns false and preserves original reason
        assert!(tel.record_halt("LEVEL-4 HALT: global unhedged exposure $756.52 > $700.00".into()));
        assert!(!tel.record_halt("second reason ignored".into()));
        let v: serde_json::Value = serde_json::from_str(&tel.render_health_json()).unwrap();
        assert_eq!(v["halted"], true);
        assert_eq!(
            v["halt_reason"],
            "LEVEL-4 HALT: global unhedged exposure $756.52 > $700.00"
        );
        assert!(v["halt_ts_us"].as_i64().unwrap_or(0) > 0);
        assert_eq!(v["risk_snapshot"]["global_unhedged_exposure_usd"], 298.5);
        assert_eq!(v["risk_snapshot"]["top_unhedged_symbols"][0][0], "CC");
        assert_eq!(v["risk_snapshot"]["venue_circuits_open"][0], "hl-main");
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
