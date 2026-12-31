use crate::precision::{clamp_post_only_price, floor_to_step, round_price};
use crate::types::{InstrumentSpec, MarketBbo, Side, VolTaskConfig};
use std::collections::VecDeque;

/// Online microstructure signal state for a single symbol under Mode M5 (`SingleVenueMm`).
/// Mirrors the battle-tested `hl-mm` v2.4 signal pipeline:
/// - Ratio-normalized Dual-EWMA `ln(maker_mid / leader_mid)` (30s fast / 240s slow, ±25bp surprise clamp)
/// - Multi-horizon Binance Futures toxic jump detector (250ms & 1500ms)
/// - Per-side post-fill cooldown & hard-stop freeze
/// - Realized 15s markout EWMA for adaptive adverse-selection widening
#[derive(Debug, Clone)]
pub struct MmSymbolSignal {
    pub log_ratio_fast: f64,
    pub log_ratio_slow: f64,
    pub ratio_init: bool,
    pub last_ratio_ts_ms: i64,

    pub last_leader_px: f64,
    pub last_leader_ts_ms: i64,
    pub vol_ewma_bps: f64,
    leader_hist: VecDeque<(i64, f64)>,

    pub bid_toxic_until_ms: i64,
    pub ask_toxic_until_ms: i64,
    pub bid_fill_cd_until_ms: i64,
    pub ask_fill_cd_until_ms: i64,
    pub hard_stop_until_ms: i64,

    pub markout_15s_ewma_bps: f64,
    pub markout_samples: u64,
}

impl Default for MmSymbolSignal {
    fn default() -> Self {
        Self {
            log_ratio_fast: 0.0,
            log_ratio_slow: 0.0,
            ratio_init: false,
            last_ratio_ts_ms: 0,
            last_leader_px: 0.0,
            last_leader_ts_ms: 0,
            vol_ewma_bps: 0.0,
            leader_hist: VecDeque::with_capacity(64),
            bid_toxic_until_ms: 0,
            ask_toxic_until_ms: 0,
            bid_fill_cd_until_ms: 0,
            ask_fill_cd_until_ms: 0,
            hard_stop_until_ms: 0,
            markout_15s_ewma_bps: 0.0,
            markout_samples: 0,
        }
    }
}

impl MmSymbolSignal {
    /// Update from Binance-F leader tick. Returns signed jump (bps) over max(|250ms|, |1500ms|).
    pub fn on_leader_tick(
        &mut self,
        leader_px: f64,
        now_ms: i64,
        toxic_jump_bps: f64,
        toxic_cd_ms: i64,
    ) -> f64 {
        if !(leader_px > 0.0 && leader_px.is_finite()) {
            return 0.0;
        }
        if self.last_leader_px > 0.0 && now_ms > self.last_leader_ts_ms {
            let ret_bps = ((leader_px / self.last_leader_px) - 1.0).abs() * 1e4;
            let dt_s = ((now_ms - self.last_leader_ts_ms) as f64 / 1000.0).min(30.0);
            let alpha = 1.0 - (-dt_s / 25.0).exp();
            self.vol_ewma_bps = (1.0 - alpha) * self.vol_ewma_bps + alpha * ret_bps.min(40.0);
        }
        self.last_leader_px = leader_px;
        self.last_leader_ts_ms = now_ms;

        let should_push = self
            .leader_hist
            .back()
            .map(|&(t, _)| now_ms - t >= 25)
            .unwrap_or(true);
        if should_push {
            self.leader_hist.push_back((now_ms, leader_px));
        }
        while let Some(&(t, _)) = self.leader_hist.front() {
            if now_ms - t > 2_500 {
                self.leader_hist.pop_front();
            } else {
                break;
            }
        }

        let j250 = self.signed_jump_bps(leader_px, now_ms, 250);
        let j1500 = self.signed_jump_bps(leader_px, now_ms, 1500);
        let jump = if j250.abs() >= j1500.abs() { j250 } else { j1500 };

        let cd = toxic_cd_ms.max(500);
        if jump <= -toxic_jump_bps {
            self.bid_toxic_until_ms = self.bid_toxic_until_ms.max(now_ms + cd);
        }
        if jump >= toxic_jump_bps {
            self.ask_toxic_until_ms = self.ask_toxic_until_ms.max(now_ms + cd);
        }
        jump
    }

    /// Update persistent cross-venue log ratio `ln(maker_mid / leader_mid)` with ±25bp surprise clamp.
    pub fn update_ratio(&mut self, maker_mid: f64, leader_mid: f64, now_ms: i64) {
        if !(maker_mid > 0.0 && leader_mid > 0.0 && maker_mid.is_finite() && leader_mid.is_finite())
        {
            return;
        }
        let lr = (maker_mid / leader_mid).ln();
        if !lr.is_finite() {
            return;
        }
        if !self.ratio_init {
            self.log_ratio_fast = lr;
            self.log_ratio_slow = lr;
            self.ratio_init = true;
            self.last_ratio_ts_ms = now_ms;
            return;
        }
        let dt_s = ((now_ms - self.last_ratio_ts_ms).max(1) as f64 / 1000.0).min(60.0);
        self.last_ratio_ts_ms = now_ms;
        let bounded = lr
            .max(self.log_ratio_slow - 0.0025)
            .min(self.log_ratio_slow + 0.0025);
        let af = 1.0 - (-dt_s * std::f64::consts::LN_2 / 30.0).exp();
        let asw = 1.0 - (-dt_s * std::f64::consts::LN_2 / 240.0).exp();
        self.log_ratio_fast += af * (bounded - self.log_ratio_fast);
        self.log_ratio_slow += asw * (bounded - self.log_ratio_slow);
    }

    pub fn effective_ratio(&self) -> f64 {
        (0.70 * self.log_ratio_fast + 0.30 * self.log_ratio_slow).exp()
    }

    pub fn fair_price(&self, leader_mid: f64, fallback_mid: f64) -> f64 {
        if self.ratio_init && leader_mid > 0.0 {
            leader_mid * self.effective_ratio()
        } else {
            fallback_mid
        }
    }

    pub fn is_bid_toxic(&self, now_ms: i64) -> bool {
        now_ms < self.bid_toxic_until_ms
    }

    pub fn is_ask_toxic(&self, now_ms: i64) -> bool {
        now_ms < self.ask_toxic_until_ms
    }

    pub fn record_fill_cooldown(&mut self, side: Side, now_ms: i64, cooldown_ms: i64) {
        if cooldown_ms <= 0 {
            return;
        }
        match side {
            Side::Buy => {
                self.bid_fill_cd_until_ms = self.bid_fill_cd_until_ms.max(now_ms + cooldown_ms);
            }
            Side::Sell => {
                self.ask_fill_cd_until_ms = self.ask_fill_cd_until_ms.max(now_ms + cooldown_ms);
            }
        }
    }

    pub fn record_hard_stop(&mut self, now_ms: i64, cooldown_secs: u64) {
        self.hard_stop_until_ms = self
            .hard_stop_until_ms
            .max(now_ms + (cooldown_secs as i64) * 1000);
    }

    pub fn record_markout(&mut self, markout_bps: f64) {
        if !markout_bps.is_finite() {
            return;
        }
        let c = markout_bps.clamp(-50.0, 50.0);
        if self.markout_samples == 0 {
            self.markout_15s_ewma_bps = c;
        } else {
            self.markout_15s_ewma_bps = 0.85 * self.markout_15s_ewma_bps + 0.15 * c;
        }
        self.markout_samples += 1;
    }

    fn signed_jump_bps(&self, cur_px: f64, now_ms: i64, window_ms: i64) -> f64 {
        let cutoff = now_ms - window_ms;
        for &(t, px) in &self.leader_hist {
            if t >= cutoff && px > 0.0 {
                return (cur_px / px - 1.0) * 1e4;
            }
        }
        0.0
    }
}

/// Net inventory state for one symbol in Mode M5 (`SingleVenueMm`).
#[derive(Debug, Clone, Copy, Default)]
pub struct MmPosition {
    /// Signed base quantity (>0 long, <0 short).
    pub qty: f64,
    pub avg_entry_px: f64,
    pub open_ts_ms: i64,
}

impl MmPosition {
    /// Apply a fill and return `(closed_qty, realized_price_pnl_usd)`.
    pub fn apply_fill(&mut self, side: Side, price: f64, qty: f64, now_ms: i64) -> (f64, f64) {
        if qty <= 1e-12 || price <= 0.0 {
            return (0.0, 0.0);
        }
        let signed = qty * side.sign();
        let prev = self.qty;
        if prev.abs() < 1e-12 {
            self.qty = signed;
            self.avg_entry_px = price;
            self.open_ts_ms = now_ms;
            return (0.0, 0.0);
        }
        if prev.signum() == signed.signum() {
            let new_abs = prev.abs() + qty;
            self.avg_entry_px = (prev.abs() * self.avg_entry_px + qty * price) / new_abs;
            self.qty = prev + signed;
            return (0.0, 0.0);
        }
        let closed = prev.abs().min(qty);
        let rpnl = (price - self.avg_entry_px) * closed * prev.signum();
        let rem = prev + signed;
        if rem.abs() < 1e-12 {
            self.qty = 0.0;
            self.avg_entry_px = 0.0;
            self.open_ts_ms = 0;
        } else if rem.signum() == prev.signum() {
            self.qty = rem;
        } else {
            // Flipped side cleanly
            self.qty = rem;
            self.avg_entry_px = price;
            self.open_ts_ms = now_ms;
        }
        (closed, rpnl)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct MmQuoteTarget {
    pub price: f64,
    pub qty: f64,
    pub reduce_only: bool,
}

#[derive(Debug, Clone)]
pub struct MmQuoteDecision {
    pub fair_px: f64,
    pub disloc_bps: f64,
    pub bid: Option<MmQuoteTarget>,
    pub ask: Option<MmQuoteTarget>,
    pub urgent_cancel_bid: bool,
    pub urgent_cancel_ask: bool,
    /// `(close_side, qty, limit_px)` ONLY when hard stop-loss breached
    pub emergency_flatten: Option<(Side, f64, f64)>,
    pub note: &'static str,
}

/// Pure deterministic M5 single-venue Pure-Maker quote calculator.
/// Supports two regimes seamlessly via `cfg.mm_lag_arm_bps`:
/// - `mm_lag_arm_bps <= 0.0`: continuous two-sided MM on wide-spread 0bp venues (e.g. Lighter Standard, Bulk alts)
/// - `mm_lag_arm_bps > 0.0`: Binance-lead lag-only entry mode for ultra-tight 0.01bp books (e.g. Bulk BTC/ETH/SOL)
#[allow(clippy::too_many_arguments)]
pub fn compute_mm_quote(
    now_ms: i64,
    maker_bbo: &MarketBbo,
    leader_mid: Option<f64>,
    spec: &InstrumentSpec,
    sig: &MmSymbolSignal,
    pos: MmPosition,
    allow_new_entries: bool,
    wear_widen_bps: f64,
    cfg: &VolTaskConfig,
) -> MmQuoteDecision {
    let m_mid = maker_bbo.mid();
    if !maker_bbo.is_valid() || m_mid <= 0.0 {
        return MmQuoteDecision {
            fair_px: 0.0,
            disloc_bps: 0.0,
            bid: None,
            ask: None,
            urgent_cancel_bid: true,
            urgent_cancel_ask: true,
            emergency_flatten: None,
            note: "invalid_bbo",
        };
    }

    let fair_px = match leader_mid.filter(|p| *p > 0.0) {
        Some(lm) => sig.fair_price(lm, m_mid),
        None => m_mid,
    };
    let disloc_bps = if fair_px > 0.0 {
        (m_mid / fair_px - 1.0) * 1e4
    } else {
        0.0
    };

    let pos_ntl = pos.qty * m_mid;
    let abs_pos_ntl = pos_ntl.abs();
    let has_pos = pos.qty.abs() >= spec.min_qty.max(spec.qty_step * 0.5)
        && abs_pos_ntl >= spec.min_notional * 0.5;
    let hold_s = if has_pos && pos.open_ts_ms > 0 {
        ((now_ms - pos.open_ts_ms).max(0) as f64) / 1000.0
    } else {
        0.0
    };

    // 1. Extreme tail-risk hard stop-loss (prevents runaway directional squeeze)
    if has_pos && pos.avg_entry_px > 0.0 && cfg.mm_hard_stop_bps > 0.0 {
        let upnl_bps = if pos.qty > 0.0 {
            (maker_bbo.bid / pos.avg_entry_px - 1.0) * 1e4
        } else {
            (1.0 - maker_bbo.ask / pos.avg_entry_px) * 1e4
        };
        if upnl_bps <= -cfg.mm_hard_stop_bps {
            let close_side = if pos.qty > 0.0 { Side::Sell } else { Side::Buy };
            let slip = cfg.ioc_slippage_bps.max(15.0) / 10_000.0;
            let raw_px = match close_side {
                Side::Sell => maker_bbo.bid * (1.0 - slip),
                Side::Buy => maker_bbo.ask * (1.0 + slip),
            };
            let px = round_price(spec, raw_px, close_side, false);
            let qty = floor_to_step(pos.qty.abs(), spec.qty_step);
            return MmQuoteDecision {
                fair_px,
                disloc_bps,
                bid: None,
                ask: None,
                urgent_cancel_bid: true,
                urgent_cancel_ask: true,
                emergency_flatten: (qty >= spec.min_qty).then_some((close_side, qty, px)),
                note: "mm_hard_stop_flatten",
            };
        }
    }

    let bid_toxic = sig.is_bid_toxic(now_ms);
    let ask_toxic = sig.is_ask_toxic(now_ms);
    let bid_cd = now_ms < sig.bid_fill_cd_until_ms;
    let ask_cd = now_ms < sig.ask_fill_cd_until_ms;
    let frozen = now_ms < sig.hard_stop_until_ms;

    // Never double-down into an already underwater position (>4bp unrealized loss)
    let underwater = has_pos && pos.avg_entry_px > 0.0 && {
        let upnl_bps = if pos.qty > 0.0 {
            (maker_bbo.bid / pos.avg_entry_px - 1.0) * 1e4
        } else {
            (1.0 - maker_bbo.ask / pos.avg_entry_px) * 1e4
        };
        upnl_bps < -4.0
    };

    // Adaptive adverse-selection widening when realized markout is negative
    let adv_widen = if sig.markout_samples >= 5 && sig.markout_15s_ewma_bps < -0.5 {
        (-sig.markout_15s_ewma_bps * 0.50).min(4.0)
    } else {
        0.0
    };

    let max_pos = cfg.mm_max_pos_notional_usd.max(cfg.notional_per_cycle_usd);
    let clip_usd = cfg.notional_per_cycle_usd.max(spec.min_notional * 1.2);
    let q = (pos_ntl / max_pos).clamp(-1.5, 1.5);
    let res_px = fair_px * (1.0 - q * cfg.mm_inv_skew_bps * 1e-4);

    let tighten_span = (cfg.mm_exit_tighten_secs.max(10)) as f64;
    let exit_urgency = if has_pos && hold_s > 8.0 {
        ((hold_s - 8.0) / tighten_span).clamp(0.0, 1.0)
    } else {
        0.0
    };

    let is_long = has_pos && pos.qty > 0.0;
    let is_short = has_pos && pos.qty < 0.0;
    let m_spd = maker_bbo.spread_bps();
    let entry_edge = (cfg.mm_edge_bps + adv_widen + wear_widen_bps).max(0.05);
    let open_ok = allow_new_entries && !frozen && !underwater && disloc_bps.abs() <= 40.0;

    let (bid_entry_ok, ask_entry_ok) = if cfg.mm_lag_arm_bps > 0.0 {
        // Lag-only mode for ultra-tight books (Bulk BTC/ETH/SOL):
        // Only quote the side where Maker lags Binance Fair by >= mm_lag_arm_bps!
        let b_ok = open_ok
            && sig.ratio_init
            && disloc_bps <= -cfg.mm_lag_arm_bps
            && !bid_toxic
            && !bid_cd
            && (abs_pos_ntl + clip_usd <= max_pos + 1e-6);
        let a_ok = open_ok
            && sig.ratio_init
            && disloc_bps >= cfg.mm_lag_arm_bps
            && !ask_toxic
            && !ask_cd
            && (abs_pos_ntl + clip_usd <= max_pos + 1e-6);
        (b_ok, a_ok)
    } else {
        // Continuous two-sided pure-maker mode on wide-spread books (Lighter Standard / Bulk alts)
        let spd_ok = m_spd >= cfg.mm_min_spread_bps;
        let b_ok = open_ok
            && spd_ok
            && !bid_toxic
            && !bid_cd
            && (abs_pos_ntl + clip_usd <= max_pos + 1e-6);
        let a_ok = open_ok
            && spd_ok
            && !ask_toxic
            && !ask_cd
            && (abs_pos_ntl + clip_usd <= max_pos + 1e-6);
        (b_ok, a_ok)
    };

    // Reducing exit side NEVER waits on fill cooldown and always unwinds passively
    let want_bid = if is_short {
        !bid_toxic || exit_urgency >= 0.60
    } else {
        bid_entry_ok
    };
    let want_ask = if is_long {
        !ask_toxic || exit_urgency >= 0.60
    } else {
        ask_entry_ok
    };

    let quant_qty = |raw_q: f64, px: f64| -> Option<f64> {
        let q_fl = floor_to_step(raw_q, spec.qty_step);
        if q_fl >= spec.min_qty && q_fl * px >= spec.min_notional {
            Some(q_fl)
        } else {
            None
        }
    };

    let bid = if want_bid {
        let raw_px = if is_short {
            let eff_edge = (cfg.mm_edge_bps * (1.0 - exit_urgency)).max(0.0);
            let target = res_px * (1.0 - eff_edge * 1e-4);
            // If spread >= 1.2bp allow stepping inside toward ask-tick; else join best bid
            let max_cap = if m_spd >= 1.2 {
                maker_bbo.ask - spec.tick_size
            } else {
                maker_bbo.bid
            };
            target.min(max_cap)
        } else {
            let target = res_px * (1.0 - entry_edge * 1e-4);
            let max_cap = if m_spd >= 2.2 && cfg.mm_lag_arm_bps <= 0.0 {
                maker_bbo.bid + spec.tick_size
            } else {
                maker_bbo.bid
            };
            target.min(max_cap)
        };
        let px = clamp_post_only_price(spec, maker_bbo, Side::Buy, raw_px);
        let raw_q = if is_short {
            let abs_q = pos.qty.abs();
            if abs_q * px > clip_usd * 1.25 {
                (clip_usd / px).min(abs_q)
            } else {
                abs_q
            }
        } else {
            clip_usd / px
        };
        quant_qty(raw_q, px).map(|qty| MmQuoteTarget {
            price: px,
            qty,
            reduce_only: is_short,
        })
    } else {
        None
    };

    let ask = if want_ask {
        let raw_px = if is_long {
            let eff_edge = (cfg.mm_edge_bps * (1.0 - exit_urgency)).max(0.0);
            let target = res_px * (1.0 + eff_edge * 1e-4);
            let min_flr = if m_spd >= 1.2 {
                maker_bbo.bid + spec.tick_size
            } else {
                maker_bbo.ask
            };
            target.max(min_flr)
        } else {
            let target = res_px * (1.0 + entry_edge * 1e-4);
            let min_flr = if m_spd >= 2.2 && cfg.mm_lag_arm_bps <= 0.0 {
                maker_bbo.ask - spec.tick_size
            } else {
                maker_bbo.ask
            };
            target.max(min_flr)
        };
        let px = clamp_post_only_price(spec, maker_bbo, Side::Sell, raw_px);
        let raw_q = if is_long {
            let abs_q = pos.qty.abs();
            if abs_q * px > clip_usd * 1.25 {
                (clip_usd / px).min(abs_q)
            } else {
                abs_q
            }
        } else {
            clip_usd / px
        };
        quant_qty(raw_q, px).map(|qty| MmQuoteTarget {
            price: px,
            qty,
            reduce_only: is_long,
        })
    } else {
        None
    };

    let note = if bid_toxic || ask_toxic {
        "mm_toxic_guard"
    } else if has_pos {
        "mm_unwinding"
    } else if bid.is_some() || ask.is_some() {
        "mm_quoting"
    } else if cfg.mm_lag_arm_bps > 0.0 {
        "mm_lag_standby"
    } else if m_spd < cfg.mm_min_spread_bps {
        "mm_spread_tight"
    } else {
        "mm_idle"
    };

    MmQuoteDecision {
        fair_px,
        disloc_bps,
        bid,
        ask,
        urgent_cancel_bid: bid_toxic && bid.is_none(),
        urgent_cancel_ask: ask_toxic && ask.is_none(),
        emergency_flatten: None,
        note,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AssetClass, DirectionPolicy, VenueId, VolMode};

    fn test_spec() -> InstrumentSpec {
        InstrumentSpec {
            venue: VenueId::Lighter,
            symbol: "DOGE".into(),
            venue_symbol: "DOGE".into(),
            market_id: 1,
            tick_size: 0.00001,
            qty_step: 1.0,
            price_decimals: 5,
            size_decimals: 0,
            min_qty: 1.0,
            min_notional: 5.0,
            max_leverage: 20.0,
            maker_fee_bps: 0.0,
            taker_fee_bps: 0.0,
        }
    }

    fn test_mm_cfg() -> VolTaskConfig {
        VolTaskConfig {
            id: "lt-mm".into(),
            name: "Lighter MM".into(),
            mode: VolMode::SingleVenueMm,
            asset_class: AssetClass::Crypto,
            primary_venue: VenueId::Lighter,
            hedge_venue: VenueId::Lighter,
            count_hedge_as_target: false,
            symbols: vec!["DOGE".into()],
            notional_per_cycle_usd: 200.0,
            size_jitter_pct: 0.0,
            daily_target_volume_usd: 300_000.0,
            daily_burn_cap_usd: 15.0,
            rolling_wear_warn_bps: 1.0,
            rolling_wear_halt_bps: 2.0,
            rolling_wear_window_usd: 20_000.0,
            hold_min_secs: 0,
            hold_max_secs: 0,
            cooldown_min_secs: 0,
            cooldown_max_secs: 0,
            entry_offset_bps: 0.0,
            max_entry_adverse_basis_bps: 0.0,
            exit_start_edge_bps: 0.0,
            exit_end_edge_bps: 0.0,
            chase_timeout_ms: 0,
            chase_adverse_bps: 0.0,
            toxic_jump_bps: 1.5,
            equity_jump_pull_bps: 4.5,
            eod_flatten_equity: false,
            ioc_slippage_bps: 25.0,
            max_order_age_secs: 120,
            direction_policy: DirectionPolicy::Auto,
            min_funding_carry_apr_pct: 0.0,
            carry_extend_hold_max_secs: 0,
            leverage: 10,
            max_concurrent_cycles: 1,
            require_zero_fee_hedge: false,
            entry_fair_pull_bps: 0.0,
            entry_requote_ms: 3500,
            mm_max_pos_notional_usd: 600.0,
            mm_min_spread_bps: 0.8,
            mm_edge_bps: 0.35,
            mm_inv_skew_bps: 4.0,
            mm_lag_arm_bps: 0.0,
            mm_min_requote_ms: 2000,
            mm_deadband_bps: 0.8,
            mm_hard_stop_bps: 45.0,
            mm_exit_tighten_secs: 60,
        }
    }

    #[test]
    fn mm_position_tracks_vwap_and_realized_pnl() {
        let mut p = MmPosition::default();
        assert_eq!(p.apply_fill(Side::Buy, 100.0, 2.0, 1000), (0.0, 0.0));
        assert_eq!(p.apply_fill(Side::Buy, 102.0, 2.0, 2000), (0.0, 0.0));
        assert!((p.avg_entry_px - 101.0).abs() < 1e-9);
        let (closed, rpnl) = p.apply_fill(Side::Sell, 103.0, 4.0, 3000);
        assert!((closed - 4.0).abs() < 1e-9);
        assert!((rpnl - 8.0).abs() < 1e-9);
        assert!(p.qty.abs() < 1e-12);
    }

    #[test]
    fn mm_quote_skews_and_pulls_toxic_side() {
        let spec = test_spec();
        let cfg = test_mm_cfg();
        let bbo = MarketBbo {
            bid: 0.10000,
            ask: 0.10003, // 3.0bp spread
            bid_size: 5000.0,
            ask_size: 5000.0,
            mark: 0.100015,
            funding_rate_hourly: 0.0,
            ts_ms: 10_000,
        };
        let mut sig = MmSymbolSignal::default();
        sig.update_ratio(bbo.mid(), bbo.mid(), 9_000);
        sig.on_leader_tick(bbo.mid(), 9_000, 1.5, 2500);

        // Flat -> quotes both Bid and Ask strictly inside PostOnly bounds
        let d_flat = compute_mm_quote(10_000, &bbo, Some(bbo.mid()), &spec, &sig, MmPosition::default(), true, 0.0, &cfg);
        assert!(d_flat.bid.is_some() && d_flat.ask.is_some());
        assert!(d_flat.bid.unwrap().price < bbo.ask);
        assert!(d_flat.ask.unwrap().price > bbo.bid);

        // Sharp leader drop -> urgent_cancel_bid true, ask still quotable!
        sig.on_leader_tick(bbo.mid() * (1.0 - 3.0e-4), 10_100, 1.5, 2500);
        let d_tox = compute_mm_quote(10_100, &bbo, Some(bbo.mid() * (1.0 - 3.0e-4)), &spec, &sig, MmPosition::default(), true, 0.0, &cfg);
        assert!(d_tox.bid.is_none() && d_tox.urgent_cancel_bid);
        assert!(d_tox.ask.is_some());
    }

    #[test]
    fn mm_lag_arm_mode_stays_standby_when_aligned_and_quotes_on_lag() {
        let spec = test_spec();
        let mut cfg = test_mm_cfg();
        cfg.mm_lag_arm_bps = 1.0;
        cfg.mm_min_spread_bps = 0.0;
        let bbo = MarketBbo {
            bid: 0.10000,
            ask: 0.10001,
            bid_size: 5000.0,
            ask_size: 5000.0,
            mark: 0.100005,
            funding_rate_hourly: 0.0,
            ts_ms: 10_000,
        };
        let mut sig = MmSymbolSignal::default();
        sig.update_ratio(bbo.mid(), bbo.mid(), 9_000);

        // Aligned -> standby (no entry quotes!)
        let d0 = compute_mm_quote(10_000, &bbo, Some(bbo.mid()), &spec, &sig, MmPosition::default(), true, 0.0, &cfg);
        assert!(d0.bid.is_none() && d0.ask.is_none());
        assert_eq!(d0.note, "mm_lag_standby");

        // Leader surges +2bp while Maker hasn't moved -> disloc ~ -2bp <= -1bp -> arms Bid!
        let leader_up = bbo.mid() * (1.0 + 2.0e-4);
        let d1 = compute_mm_quote(10_100, &bbo, Some(leader_up), &spec, &sig, MmPosition::default(), true, 0.0, &cfg);
        assert!(d1.bid.is_some());
        assert!(d1.ask.is_none());
    }
}
