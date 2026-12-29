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
    pub maker_fee_bps: f64,

    pub realized_pnl_usd: f64,
    pub fees_usd: f64,
    pub volume_usd: f64,
    pub fill_count: u64,
    pub maker_fills: u64,
    pub taker_fills: u64,
    /// Legacy reduce-fill count (kept for backward compatibility)
    pub roundtrips: u64,
    pub win_roundtrips: u64,

    // Strict flat-to-flat completed cycle accounting (deducts BOTH entry & exit prorated fees!)
    pub completed_cycles: u64,
    pub win_cycles: u64,
    pub fast_15s_cycles: u64,
    pub completed_cycles_net_pnl_usd: f64,
    pub max_single_cycle_profit_usd: f64,
    pub cycle_opened_notional_total_usd: f64,
    pub cycle_closed_15s_notional_total_usd: f64,
    // Current in-flight cycle accumulators
    cur_cycle_rpnl_usd: f64,
    cur_cycle_fees_usd: f64,
    cur_cycle_open_ts_ms: i64,
    cur_cycle_opened_notional_usd: f64,
    cur_cycle_closed_15s_notional_usd: f64,

    pub hold_secs: VecDeque<f64>,
    pub cycle_hold_secs: VecDeque<f64>,

    pub markout: MarkoutAgg,
    pub sim_requests: u64,
    pub toxic_pulls: u64,
    pub trades_seen: u64,
    pub alo_rejections: u64,
    pub cancel_race_fills: u64,
    pub trade_through_fills: u64,
    pub queue_fills: u64,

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
    pub fn new(
        symbol: String,
        track: TrackKind,
        maker_venue: &str,
        leader_venue: &str,
        maker_fee_bps: f64,
    ) -> Self {
        Self {
            symbol,
            track,
            maker_venue: maker_venue.to_string(),
            leader_venue: leader_venue.to_string(),
            qty: 0.0,
            avg_entry_px: 0.0,
            open_ts_ms: 0,
            maker_fee_bps,
            realized_pnl_usd: 0.0,
            fees_usd: 0.0,
            volume_usd: 0.0,
            fill_count: 0,
            maker_fills: 0,
            taker_fills: 0,
            roundtrips: 0,
            win_roundtrips: 0,
            completed_cycles: 0,
            win_cycles: 0,
            fast_15s_cycles: 0,
            completed_cycles_net_pnl_usd: 0.0,
            max_single_cycle_profit_usd: 0.0,
            cycle_opened_notional_total_usd: 0.0,
            cycle_closed_15s_notional_total_usd: 0.0,
            cur_cycle_rpnl_usd: 0.0,
            cur_cycle_fees_usd: 0.0,
            cur_cycle_open_ts_ms: 0,
            cur_cycle_opened_notional_usd: 0.0,
            cur_cycle_closed_15s_notional_usd: 0.0,
            hold_secs: VecDeque::with_capacity(512),
            cycle_hold_secs: VecDeque::with_capacity(512),
            markout: MarkoutAgg::default(),
            sim_requests: 0,
            toxic_pulls: 0,
            trades_seen: 0,
            alo_rejections: 0,
            cancel_race_fills: 0,
            trade_through_fills: 0,
            queue_fills: 0,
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

    /// Synchronize authoritative exchange position during live boot or reconnect reconcile.
    pub fn restore_exchange_position(&mut self, qty: f64, entry_px: f64, now_ms: i64) {
        if qty.abs() <= 1e-12 {
            self.qty = 0.0;
            self.avg_entry_px = 0.0;
            self.open_ts_ms = 0;
            self.cur_cycle_rpnl_usd = 0.0;
            self.cur_cycle_fees_usd = 0.0;
            self.cur_cycle_open_ts_ms = 0;
            self.cur_cycle_opened_notional_usd = 0.0;
            self.cur_cycle_closed_15s_notional_usd = 0.0;
        } else {
            let was_flat = self.qty.abs() <= 1e-12 || self.qty.signum() != qty.signum();
            self.qty = qty;
            if entry_px > 0.0 {
                self.avg_entry_px = entry_px;
            }
            if was_flat || self.open_ts_ms == 0 {
                self.open_ts_ms = now_ms;
                self.cur_cycle_open_ts_ms = now_ms;
                self.cur_cycle_rpnl_usd = 0.0;
                self.cur_cycle_fees_usd = 0.0;
                self.cur_cycle_opened_notional_usd = (qty.abs() * self.avg_entry_px).max(0.0);
                self.cur_cycle_closed_15s_notional_usd = 0.0;
            }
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

    /// Conservative mark-to-executable-exit uPnL: values Long inventory at `last_maker_bid` minus
    /// passive exit fee and Short inventory at `last_maker_ask` minus passive exit fee.
    pub fn unrealized_exec_pnl_usd(&self) -> f64 {
        if self.qty.abs() <= 1e-12 || self.avg_entry_px <= 0.0 {
            return 0.0;
        }
        let exit_px = if self.qty > 0.0 {
            if self.last_maker_bid > 0.0 { self.last_maker_bid } else { self.last_maker_mid }
        } else if self.last_maker_ask > 0.0 {
            self.last_maker_ask
        } else {
            self.last_maker_mid
        };
        if exit_px <= 0.0 {
            return 0.0;
        }
        let est_exit_fee = (self.qty.abs() * exit_px) * self.maker_fee_bps * 1e-4;
        self.qty * (exit_px - self.avg_entry_px) - est_exit_fee
    }

    pub fn net_pnl_usd(&self) -> f64 {
        self.realized_pnl_usd + self.unrealized_pnl_usd() - self.fees_usd
    }

    pub fn exec_net_pnl_usd(&self) -> f64 {
        self.realized_pnl_usd + self.unrealized_exec_pnl_usd() - self.fees_usd
    }

    /// Returns `true` if applying a fill of `side` opens/increases inventory (as opposed to reducing).
    pub fn is_opening_fill(&self, side: Side) -> bool {
        if self.qty.abs() <= 1e-12 {
            return true;
        }
        let signed = match side {
            Side::Buy => 1.0,
            Side::Sell => -1.0,
        };
        self.qty.signum() == signed
    }

    fn finish_cycle(&mut self, hold_sec: f64) {
        let cycle_net = self.cur_cycle_rpnl_usd - self.cur_cycle_fees_usd;
        self.completed_cycles += 1;
        if cycle_net > 0.0 {
            self.win_cycles += 1;
        }
        if hold_sec <= 15.0 {
            self.fast_15s_cycles += 1;
        }
        self.completed_cycles_net_pnl_usd += cycle_net;
        if cycle_net > self.max_single_cycle_profit_usd {
            self.max_single_cycle_profit_usd = cycle_net;
        }
        self.cycle_opened_notional_total_usd += self.cur_cycle_opened_notional_usd;
        self.cycle_closed_15s_notional_total_usd += self
            .cur_cycle_closed_15s_notional_usd
            .min(self.cur_cycle_opened_notional_usd);
        if self.cycle_hold_secs.len() >= 512 {
            self.cycle_hold_secs.pop_front();
        }
        self.cycle_hold_secs.push_back(hold_sec);

        self.cur_cycle_rpnl_usd = 0.0;
        self.cur_cycle_fees_usd = 0.0;
        self.cur_cycle_open_ts_ms = 0;
        self.cur_cycle_opened_notional_usd = 0.0;
        self.cur_cycle_closed_15s_notional_usd = 0.0;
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
            // Fresh open -> start new cycle
            self.qty = signed;
            self.avg_entry_px = px;
            self.open_ts_ms = now_ms;
            self.cur_cycle_open_ts_ms = now_ms;
            self.cur_cycle_rpnl_usd = 0.0;
            self.cur_cycle_fees_usd = fee_usd;
            self.cur_cycle_opened_notional_usd = notional;
            self.cur_cycle_closed_15s_notional_usd = 0.0;
        } else if self.qty.signum() == signed.signum() {
            // Adding to existing position -> weighted average entry + add to active cycle
            let new_qty = self.qty + signed;
            self.avg_entry_px =
                (self.qty.abs() * self.avg_entry_px + qty * px) / new_qty.abs().max(1e-12);
            self.qty = new_qty;
            self.cur_cycle_fees_usd += fee_usd;
            self.cur_cycle_opened_notional_usd += notional;
        } else {
            // Reducing / closing / flipping existing position
            let close_qty = self.qty.abs().min(qty);
            let close_frac = if qty > 1e-12 { (close_qty / qty).clamp(0.0, 1.0) } else { 1.0 };
            let close_fee = fee_usd * close_frac;
            let flip_fee = fee_usd - close_fee;

            if self.qty > 0.0 {
                rpnl_delta = close_qty * (px - self.avg_entry_px);
            } else {
                rpnl_delta = close_qty * (self.avg_entry_px - px);
            }
            self.realized_pnl_usd += rpnl_delta;
            self.cur_cycle_rpnl_usd += rpnl_delta;
            self.cur_cycle_fees_usd += close_fee;

            self.roundtrips += 1;
            if rpnl_delta - close_fee > 0.0 {
                self.win_roundtrips += 1;
            }
            let hs = if self.open_ts_ms > 0 {
                ((now_ms - self.open_ts_ms).max(0) as f64) / 1000.0
            } else {
                0.0
            };
            if self.open_ts_ms > 0 {
                if self.hold_secs.len() >= 512 {
                    self.hold_secs.pop_front();
                }
                self.hold_secs.push_back(hs);
                closed_hold = Some(hs);
            }
            if self.cur_cycle_open_ts_ms > 0 && now_ms - self.cur_cycle_open_ts_ms <= 15_000 {
                self.cur_cycle_closed_15s_notional_usd += close_qty * self.avg_entry_px;
            }

            let rem = self.qty + signed;
            if rem.abs() <= 1e-10 {
                // Returned strictly flat -> close completed cycle!
                self.finish_cycle(hs);
                self.qty = 0.0;
                self.avg_entry_px = 0.0;
                self.open_ts_ms = 0;
            } else if rem.signum() == self.qty.signum() {
                // Partial close -> cycle stays active
                self.qty = rem;
            } else {
                // Flipped sides -> finish old cycle with prorated fee & start fresh cycle on tail!
                self.finish_cycle(hs);
                self.qty = rem;
                self.avg_entry_px = px;
                self.open_ts_ms = now_ms;
                self.cur_cycle_open_ts_ms = now_ms;
                self.cur_cycle_rpnl_usd = 0.0;
                self.cur_cycle_fees_usd = flip_fee;
                self.cur_cycle_opened_notional_usd = rem.abs() * px;
                self.cur_cycle_closed_15s_notional_usd = 0.0;
            }
        }
        (rpnl_delta, fee_usd, closed_hold)
    }

    pub fn hold_percentiles(&self) -> (f64, f64) {
        let src = if !self.cycle_hold_secs.is_empty() {
            &self.cycle_hold_secs
        } else {
            &self.hold_secs
        };
        if src.is_empty() {
            return (0.0, 0.0);
        }
        let mut v: Vec<f64> = src.iter().copied().collect();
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
    pub completed_cycles: u64,
    pub win_cycles: u64,
    pub cycle_win_rate_pct: f64,
    pub fast_15s_cycles: u64,
    pub completed_cycles_net_pnl_usd: f64,
    pub volume_usd: f64,
    pub realized_pnl_usd: f64,
    pub unrealized_pnl_usd: f64,
    pub unrealized_exec_pnl_usd: f64,
    pub fees_usd: f64,
    pub net_pnl_usd: f64,
    pub exec_net_pnl_usd: f64,
    pub markout_5s_bps: f64,
    pub markout_15s_bps: f64,
    pub markout_60s_bps: f64,
    pub open_markout_5s_bps: f64,
    pub open_markout_15s_bps: f64,
    pub open_markout_60s_bps: f64,
    pub hold_p50_sec: f64,
    pub hold_p95_sec: f64,
    pub sim_requests: u64,
    pub toxic_pulls: u64,
    pub trades_seen: u64,
    pub alo_rejections: u64,
    pub cancel_race_fills: u64,
}

#[derive(Debug, Serialize)]
pub struct TrackSummaryJson {
    pub track: String,
    pub symbols_loaded: usize,
    pub symbols_quoting: usize,
    pub fills: u64,
    pub maker_ratio_pct: f64,
    pub completed_cycles: u64,
    pub win_cycles: u64,
    pub fast_15s_cycles: u64,
    pub completed_cycles_net_pnl_usd: f64,
    pub volume_usd: f64,
    pub realized_pnl_usd: f64,
    pub unrealized_pnl_usd: f64,
    pub fees_usd: f64,
    pub net_pnl_usd: f64,
    pub exec_net_pnl_usd: f64,
    pub gross_notional_usd: f64,
    pub markout_5s_bps: f64,
    pub markout_15s_bps: f64,
    pub markout_60s_bps: f64,
    pub open_markout_5s_bps: f64,
    pub open_markout_15s_bps: f64,
    pub open_markout_60s_bps: f64,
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
    pub total_exec_net_pnl_usd: f64,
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
    pub total_completed_cycles: u64,
    pub total_win_cycles: u64,
    pub cycle_win_rate_pct: f64,
    pub fast_15s_cycles: u64,
    pub closed_15s_notional_pct: f64,
    pub completed_cycles_net_pnl_usd: f64,
    pub net_pnl_ex_best_cycle_usd: f64,
    pub max_single_cycle_profit_usd: f64,
    pub total_gross_notional_usd: f64,
    pub overall_markout_5s_bps: f64,
    pub overall_markout_15s_bps: f64,
    pub overall_markout_60s_bps: f64,
    pub open_markout_5s_bps: f64,
    pub open_markout_15s_bps: f64,
    pub open_markout_60s_bps: f64,
    pub hold_p50_sec: f64,
    pub hold_p95_sec: f64,
    pub total_toxic_pulls: u64,
    pub total_alo_rejections: u64,
    pub total_cancel_race_fills: u64,
    pub total_trade_through_fills: u64,
    pub total_queue_fills: u64,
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
    pub exec_net_pnl_usd: f64,
    pub daily_pnl_usd: f64,
    pub volume_usd: f64,
    pub fills: u64,
    pub completed_cycles: u64,
    pub gross_notional_usd: f64,
    pub max_dd_usd: f64,
    pub io_pnl_usd: f64,
    #[serde(default)]
    pub io_grid_pnl_usd: f64,
    pub alt_pnl_usd: f64,
    pub xyz_pnl_usd: f64,
    pub arcus_pnl_usd: f64,
    pub bulk_pnl_usd: f64,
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
    fn test_completed_flat_to_flat_cycle_deducts_both_sides_and_tracks_partial_and_flip() {
        let mut l = SymbolLedger::new("MON".into(), TrackKind::AltSpike, "hl-main", "binance-f", 1.50);
        l.last_maker_bid = 99.95;
        l.last_maker_ask = 100.05;
        l.last_maker_mid = 100.00;

        // Open Long 2.0 @ 100.00 (entry fee = $200 * 1.5bp = $0.03)
        l.apply_fill(Side::Buy, 100.0, 2.0, 1.50, false, 1_000);
        assert_eq!(l.completed_cycles, 0);

        // Partial close 1.0 @ 100.02 at t=11s (+$0.02 gross, $0.015003 exit fee) -> STILL 0 completed cycles!
        l.apply_fill(Side::Sell, 100.02, 1.0, 1.50, false, 12_000);
        assert_eq!(l.roundtrips, 1);
        assert_eq!(l.completed_cycles, 0);

        // Flip sell 2.0 @ 100.02 at t=21s: closes remaining 1.0 (+$0.02 gross) & opens Short 1.0!
        // Total cycle 1 gross = +$0.04, total cycle 1 fees = $0.03 (entry) + $0.030006 (2x exit) = $0.060006 -> NET LOSS!
        l.apply_fill(Side::Sell, 100.02, 2.0, 1.50, false, 22_000);
        assert_eq!(l.completed_cycles, 1);
        assert_eq!(l.win_cycles, 0, "cycle deducting BOTH sides fees must be classified as loss!");
        assert!((l.completed_cycles_net_pnl_usd - (0.04 - 0.060006)).abs() < 1e-5);
        assert!((l.qty - (-1.0)).abs() < 1e-9);
        // 50% of opened notional ($100 of $200) was closed within 15s
        assert!((l.cycle_closed_15s_notional_total_usd / l.cycle_opened_notional_total_usd - 0.50).abs() < 1e-6);

        // Close Short 1.0 @ 99.90 within 5s -> cycle 2 gross +$0.12, fees ~$0.03 -> NET WIN +$0.09, fast_15s=1
        l.apply_fill(Side::Buy, 99.90, 1.0, 1.50, false, 27_000);
        assert_eq!(l.completed_cycles, 2);
        assert_eq!(l.win_cycles, 1);
        assert_eq!(l.fast_15s_cycles, 1);
        assert!(l.max_single_cycle_profit_usd > 0.085);
        assert!((l.net_pnl_usd() - l.completed_cycles_net_pnl_usd).abs() < 1e-6);
    }

    #[test]
    fn test_executable_exit_mtm_penalizes_half_spread_and_exit_fee() {
        let mut l = SymbolLedger::new("NVDA".into(), TrackKind::IoMaker, "entropy-io", "hl-xyz", 0.30);
        l.apply_fill(Side::Buy, 100.0, 1.0, 0.30, false, 1_000);
        l.last_maker_bid = 99.98;
        l.last_maker_ask = 100.02;
        l.last_maker_mid = 100.00;
        assert!((l.unrealized_pnl_usd()).abs() < 1e-9);
        // Executable exit for Long is at Bid (99.98) minus 0.30bp fee (~-$0.023)
        assert!(l.unrealized_exec_pnl_usd() < -0.022);
    }
}
