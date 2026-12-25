use crate::quoter::{PositionView, TrackKind};
use crate::sim::MarkoutAgg;
use arb_core::Side;
use chrono::{TimeZone, Utc};
use serde::Serialize;
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct SymbolLedger {
    pub symbol: String,
    pub track: TrackKind,
    pub maker_venue: String,
    pub leader_venue: String,
    pub qty: f64,
    pub avg_entry_px: f64,
    pub open_ts_ms: i64,

    pub realized_pnl_usd: f64,
    pub fees_usd: f64,
    pub volume_usd: f64,
    pub fill_count: u64,
    pub maker_fills: u64,
    pub taker_fills: u64,
    pub roundtrips: u64,
    pub win_roundtrips: u64,
    pub hold_secs: VecDeque<f64>,

    pub markout: MarkoutAgg,
    pub sim_requests: u64,
    pub toxic_pulls: u64,
    pub trades_seen: u64,

    // Latest live telemetry for dashboard
    pub last_maker_bid: f64,
    pub last_maker_ask: f64,
    pub last_maker_mid: f64,
    pub last_spread_bps: f64,
    pub last_leader_mid: f64,
    pub last_fair_px: f64,
    pub last_basis_bps: f64,
    pub last_vol_bps: f64,
    pub quote_bid: Option<f64>,
    pub quote_ask: Option<f64>,
    pub status_note: String,
}

impl SymbolLedger {
    pub fn new(symbol: String, track: TrackKind, maker_venue: &str, leader_venue: &str) -> Self {
        Self {
            symbol,
            track,
            maker_venue: maker_venue.to_string(),
            leader_venue: leader_venue.to_string(),
            qty: 0.0,
            avg_entry_px: 0.0,
            open_ts_ms: 0,
            realized_pnl_usd: 0.0,
            fees_usd: 0.0,
            volume_usd: 0.0,
            fill_count: 0,
            maker_fills: 0,
            taker_fills: 0,
            roundtrips: 0,
            win_roundtrips: 0,
            hold_secs: VecDeque::with_capacity(512),
            markout: MarkoutAgg::default(),
            sim_requests: 0,
            toxic_pulls: 0,
            trades_seen: 0,
            last_maker_bid: 0.0,
            last_maker_ask: 0.0,
            last_maker_mid: 0.0,
            last_spread_bps: 0.0,
            last_leader_mid: 0.0,
            last_fair_px: 0.0,
            last_basis_bps: 0.0,
            last_vol_bps: 0.0,
            quote_bid: None,
            quote_ask: None,
            status_note: "init".into(),
        }
    }

    pub fn pos_view(&self) -> PositionView {
        PositionView {
            qty: self.qty,
            avg_entry_px: self.avg_entry_px,
            open_ts_ms: self.open_ts_ms,
        }
    }

    pub fn unrealized_pnl_usd(&self) -> f64 {
        if self.qty.abs() <= 1e-12 || self.avg_entry_px <= 0.0 || self.last_maker_mid <= 0.0 {
            return 0.0;
        }
        self.qty * (self.last_maker_mid - self.avg_entry_px)
    }

    pub fn net_pnl_usd(&self) -> f64 {
        self.realized_pnl_usd + self.unrealized_pnl_usd() - self.fees_usd
    }

    /// Apply a fill and return `(realized_pnl_delta_usd, fee_usd, closed_hold_sec_opt)`.
    pub fn apply_fill(
        &mut self,
        side: Side,
        px: f64,
        qty: f64,
        fee_bps: f64,
        is_taker: bool,
        now_ms: i64,
    ) -> (f64, f64, Option<f64>) {
        let notional = px * qty;
        let fee_usd = notional * fee_bps * 1e-4;
        self.fees_usd += fee_usd;
        self.volume_usd += notional;
        self.fill_count += 1;
        if is_taker {
            self.taker_fills += 1;
        } else {
            self.maker_fills += 1;
        }

        let signed = match side {
            Side::Buy => qty,
            Side::Sell => -qty,
        };

        let mut rpnl_delta = 0.0;
        let mut closed_hold = None;

        if self.qty.abs() <= 1e-12 {
            // Fresh open
            self.qty = signed;
            self.avg_entry_px = px;
            self.open_ts_ms = now_ms;
        } else if self.qty.signum() == signed.signum() {
            // Adding to existing position -> weighted average entry
            let new_qty = self.qty + signed;
            self.avg_entry_px =
                (self.qty.abs() * self.avg_entry_px + qty * px) / new_qty.abs().max(1e-12);
            self.qty = new_qty;
        } else {
            // Reducing / closing / flipping existing position
            let close_qty = self.qty.abs().min(qty);
            if self.qty > 0.0 {
                rpnl_delta = close_qty * (px - self.avg_entry_px);
            } else {
                rpnl_delta = close_qty * (self.avg_entry_px - px);
            }
            self.realized_pnl_usd += rpnl_delta;
            self.roundtrips += 1;
            if rpnl_delta - fee_usd > 0.0 {
                self.win_roundtrips += 1;
            }
            if self.open_ts_ms > 0 {
                let hs = ((now_ms - self.open_ts_ms).max(0) as f64) / 1000.0;
                if self.hold_secs.len() >= 512 {
                    self.hold_secs.pop_front();
                }
                self.hold_secs.push_back(hs);
                closed_hold = Some(hs);
            }

            let rem = self.qty + signed;
            if rem.abs() <= 1e-10 {
                self.qty = 0.0;
                self.avg_entry_px = 0.0;
                self.open_ts_ms = 0;
            } else if rem.signum() == self.qty.signum() {
                // Partial close -> keep avg_entry_px & open_ts_ms
                self.qty = rem;
            } else {
                // Flipped sides -> reset avg_entry_px & open_ts_ms for remaining tail
                self.qty = rem;
                self.avg_entry_px = px;
                self.open_ts_ms = now_ms;
            }
        }
        (rpnl_delta, fee_usd, closed_hold)
    }

    pub fn hold_percentiles(&self) -> (f64, f64) {
        if self.hold_secs.is_empty() {
            return (0.0, 0.0);
        }
        let mut v: Vec<f64> = self.hold_secs.iter().copied().collect();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let p50 = v[v.len() / 2];
        let p95 = v[((v.len() as f64 * 0.95) as usize).min(v.len() - 1)];
        (p50, p95)
    }
}

#[derive(Debug, Serialize)]
pub struct SymbolSnapshotJson {
    pub key: String,
    pub symbol: String,
    pub track: String,
    pub maker_venue: String,
    pub leader_venue: String,
    pub qty: f64,
    pub notional_usd: f64,
    pub avg_entry_px: f64,
    pub hold_sec: f64,
    pub maker_bid: f64,
    pub maker_ask: f64,
    pub spread_bps: f64,
    pub leader_mid: f64,
    pub fair_px: f64,
    pub basis_bps: f64,
    pub vol_bps: f64,
    pub quote_bid: Option<f64>,
    pub quote_ask: Option<f64>,
    pub status: String,
    pub fill_count: u64,
    pub maker_fills: u64,
    pub taker_fills: u64,
    pub roundtrips: u64,
    pub win_rate_pct: f64,
    pub volume_usd: f64,
    pub realized_pnl_usd: f64,
    pub unrealized_pnl_usd: f64,
    pub fees_usd: f64,
    pub net_pnl_usd: f64,
    pub markout_5s_bps: f64,
    pub markout_15s_bps: f64,
    pub markout_60s_bps: f64,
    pub hold_p50_sec: f64,
    pub hold_p95_sec: f64,
    pub sim_requests: u64,
    pub toxic_pulls: u64,
    pub trades_seen: u64,
}

#[derive(Debug, Serialize)]
pub struct TrackSummaryJson {
    pub track: String,
    pub symbols_loaded: usize,
    pub symbols_quoting: usize,
    pub fills: u64,
    pub maker_ratio_pct: f64,
    pub volume_usd: f64,
    pub realized_pnl_usd: f64,
    pub unrealized_pnl_usd: f64,
    pub fees_usd: f64,
    pub net_pnl_usd: f64,
    pub gross_notional_usd: f64,
    pub markout_5s_bps: f64,
    pub markout_15s_bps: f64,
    pub markout_60s_bps: f64,
    pub sim_requests: u64,
    pub reqs_per_dollar_vol: f64,
}

#[derive(Debug, Serialize)]
pub struct QuotaSnapshotJson {
    pub live_polled: bool,
    pub hl_used: u64,
    pub hl_cap: u64,
    pub hl_cum_vlm_usd: f64,
    pub usage_pct: f64,
    pub throttled: bool,
    pub paused_entries: bool,
    pub session_requests: u64,
    pub session_reqs_per_dollar_vol: f64,
}

#[derive(Debug, Serialize)]
pub struct MmStateSnapshot {
    pub mode: String,
    pub updated_ts_ms: i64,
    pub started_ts_ms: i64,
    pub uptime_sec: i64,
    pub capital_usd: f64,
    pub equity_usd: f64,
    pub total_net_pnl_usd: f64,
    pub daily_net_pnl_usd: f64,
    pub max_drawdown_usd: f64,
    pub daily_halted: bool,
    pub halt_reason: Option<String>,
    pub total_realized_pnl_usd: f64,
    pub total_unrealized_pnl_usd: f64,
    pub total_fees_usd: f64,
    pub total_volume_usd: f64,
    pub total_fills: u64,
    pub total_maker_fills: u64,
    pub total_taker_fills: u64,
    pub total_roundtrips: u64,
    pub win_rate_pct: f64,
    pub total_gross_notional_usd: f64,
    pub overall_markout_5s_bps: f64,
    pub overall_markout_15s_bps: f64,
    pub overall_markout_60s_bps: f64,
    pub hold_p50_sec: f64,
    pub hold_p95_sec: f64,
    pub total_toxic_pulls: u64,
    pub quota: QuotaSnapshotJson,
    pub tracks: Vec<TrackSummaryJson>,
    pub symbols: Vec<SymbolSnapshotJson>,
}

#[derive(Debug, Serialize)]
pub struct FillLogRecord<'a> {
    pub ts_ms: i64,
    pub mode: &'a str,
    pub track: &'a str,
    pub symbol: &'a str,
    pub venue: &'a str,
    pub side: &'a str,
    pub price: f64,
    pub qty: f64,
    pub notional_usd: f64,
    pub fee_bps: f64,
    pub fee_usd: f64,
    pub is_taker: bool,
    pub trigger: &'a str,
    pub rpnl_usd: f64,
    pub hold_sec: Option<f64>,
    pub pos_after: f64,
}

#[derive(Debug, Serialize)]
pub struct EquityLogRecord<'a> {
    pub ts_ms: i64,
    pub mode: &'a str,
    pub equity_usd: f64,
    pub net_pnl_usd: f64,
    pub daily_pnl_usd: f64,
    pub volume_usd: f64,
    pub fills: u64,
    pub gross_notional_usd: f64,
    pub max_dd_usd: f64,
    pub io_pnl_usd: f64,
    pub alt_pnl_usd: f64,
    pub xyz_pnl_usd: f64,
}

pub fn cst_day_key(ts_ms: i64) -> String {
    let dt = Utc
        .timestamp_millis_opt(ts_ms)
        .single()
        .unwrap_or_else(Utc::now);
    let cst = dt + chrono::Duration::hours(8);
    cst.format("%Y-%m-%d").to_string()
}

pub fn write_json_atomic<T: Serialize>(path: &Path, val: &T) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec(val)?;
    fs::write(&tmp, data)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub fn append_jsonl<T: Serialize>(path: &Path, val: &T) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut f = OpenOptions::new().create(true).append(true).open(path)?;
    let line = serde_json::to_string(val)?;
    writeln!(f, "{line}")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ledger_roundtrip_pnl_and_fees() {
        let mut l = SymbolLedger::new("NVDA".into(), TrackKind::IoMaker, "entropy-io", "hl-xyz");
        // Buy 1.5 @ 100.00 (0.30bp fee = $0.0045)
        let (r1, f1, h1) = l.apply_fill(Side::Buy, 100.0, 1.5, 0.30, false, 1000);
        assert_eq!(r1, 0.0);
        assert!((f1 - 0.0045).abs() < 1e-9);
        assert!(h1.is_none());
        assert!((l.qty - 1.5).abs() < 1e-9);

        // Sell 1.5 @ 100.04 after 5s -> gross +$0.06, fee ~$0.0045018, net +$0.051
        let (r2, _f2, h2) = l.apply_fill(Side::Sell, 100.04, 1.5, 0.30, false, 6000);
        assert!((r2 - 0.06).abs() < 1e-9);
        assert!((h2.unwrap() - 5.0).abs() < 1e-9);
        assert!(l.qty.abs() < 1e-9);
        assert_eq!(l.roundtrips, 1);
        assert_eq!(l.win_roundtrips, 1);
        assert!(l.net_pnl_usd() > 0.05);
    }
}
