use crate::precision::{clamp_post_only_price, round_price};
use crate::types::{
    AssetClass, DirectionPolicy, InstrumentSpec, MarketBbo, Side, VenueId, VolMode, VolTaskConfig,
};
use serde::{Deserialize, Serialize};

/// Lightweight xorshift64* PRNG for organic anti-pattern jitter (size, hold duration, cooldown).
#[derive(Debug, Clone)]
pub struct JitterRng {
    state: u64,
}

impl JitterRng {
    pub fn from_seed(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed },
        }
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    /// Uniform float in [0.0, 1.0)
    pub fn next_f64(&mut self) -> f64 {
        ((self.next_u64() >> 11) as f64) / ((1u64 << 53) as f64)
    }

    /// Jitter base value by +/- pct (e.g. pct=0.20 -> [0.80, 1.20] * base)
    pub fn jitter_f64(&mut self, base: f64, pct: f64) -> f64 {
        let p = pct.clamp(0.0, 0.5);
        let u = self.next_f64() * 2.0 - 1.0; // [-1, 1)
        base * (1.0 + u * p)
    }

    /// Uniform integer in [lo, hi] inclusive.
    pub fn range_u64(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            return lo;
        }
        let span = hi - lo + 1;
        lo + (self.next_u64() % span)
    }
}

/// Compute best executable Maker(Primary) + IOC(Hedge) edge in bps after stripping `eq_basis_bps`.
/// Returns `(best_side, best_edge_bps, buy_edge_bps, sell_edge_bps)`.
pub fn best_executable_edge(
    primary_bbo: &MarketBbo,
    hedge_bbo: &MarketBbo,
    eq_basis_bps: f64,
) -> (Side, f64, f64, f64) {
    if !primary_bbo.is_valid() || !hedge_bbo.is_valid() {
        return (Side::Buy, -999.0, -999.0, -999.0);
    }
    let basis_mult = 1.0 + eq_basis_bps.clamp(-40.0, 40.0) / 10_000.0;
    // Buy Primary at bid, Sell Hedge IOC at bid*basis_mult -> positive when hedge_ref > primary_bid
    let buy_edge = ((hedge_bbo.bid * basis_mult) / primary_bbo.bid - 1.0) * 10_000.0;
    // Sell Primary at ask, Buy Hedge IOC at ask*basis_mult -> positive when primary_ask > hedge_ref
    let sell_edge = (primary_bbo.ask / (hedge_bbo.ask * basis_mult) - 1.0) * 10_000.0;
    if buy_edge >= sell_edge {
        (Side::Buy, buy_edge, buy_edge, sell_edge)
    } else {
        (Side::Sell, sell_edge, buy_edge, sell_edge)
    }
}

/// Choose entry direction on Primary venue considering policy, basis edge, margin skew, and funding carry.
#[allow(clippy::too_many_arguments)]
pub fn choose_direction_with_basis(
    policy: DirectionPolicy,
    last_side: Option<Side>,
    primary_bbo: &MarketBbo,
    hedge_bbo: &MarketBbo,
    primary_free_ratio: f64,
    hedge_free_ratio: f64,
    cycle_index: u64,
    eq_basis_bps: f64,
) -> Side {
    match policy {
        DirectionPolicy::BestEdge => {
            let (side, _, _, _) = best_executable_edge(primary_bbo, hedge_bbo, eq_basis_bps);
            side
        }
        other => choose_direction(
            other,
            last_side,
            primary_bbo,
            hedge_bbo,
            primary_free_ratio,
            hedge_free_ratio,
            cycle_index,
        ),
    }
}

/// Choose entry direction on Primary venue considering:
/// 1. Explicit policy (`PrimaryLong`, `PrimaryShort`, `Alternate`)
/// 2. Margin skew protection (if one venue's free margin ratio is tight, flip bias to avoid compounding skew)
/// 3. Positive funding carry preference (in `Auto` mode)
pub fn choose_direction(
    policy: DirectionPolicy,
    last_side: Option<Side>,
    primary_bbo: &MarketBbo,
    hedge_bbo: &MarketBbo,
    primary_free_ratio: f64,
    hedge_free_ratio: f64,
    cycle_index: u64,
) -> Side {
    match policy {
        DirectionPolicy::PrimaryLong => Side::Buy,
        DirectionPolicy::PrimaryShort => Side::Sell,
        DirectionPolicy::BestEdge => {
            let (side, _, _, _) = best_executable_edge(primary_bbo, hedge_bbo, 0.0);
            side
        }
        DirectionPolicy::Alternate => match last_side {
            Some(s) => s.opposite(),
            None => {
                if cycle_index % 2 == 0 {
                    Side::Buy
                } else {
                    Side::Sell
                }
            }
        },
        DirectionPolicy::CarryAligned => {
            let long_carry = hedge_bbo.funding_rate_hourly - primary_bbo.funding_rate_hourly;
            if long_carry.abs() > 1e-9 {
                if long_carry > 0.0 {
                    Side::Buy
                } else {
                    Side::Sell
                }
            } else {
                match last_side {
                    Some(s) => s.opposite(),
                    None => Side::Buy,
                }
            }
        }
        DirectionPolicy::Auto => {
            // Only override funding carry for margin skew when one venue is actually constrained (<42% free)
            let min_free = primary_free_ratio.min(hedge_free_ratio);
            if min_free < 0.42 && (primary_free_ratio - hedge_free_ratio).abs() > 0.15 {
                if let Some(prev) = last_side {
                    return prev.opposite();
                }
            }
            let long_carry = hedge_bbo.funding_rate_hourly - primary_bbo.funding_rate_hourly;
            if long_carry.abs() > 1e-6 {
                if long_carry > 0.0 {
                    Side::Buy
                } else {
                    Side::Sell
                }
            } else {
                match last_side {
                    Some(s) => s.opposite(),
                    None => Side::Buy,
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct QuoteDecision {
    pub price: f64,
    pub allowed: bool,
    pub reason: String,
}

/// Compute basis-gated PostOnly entry quote price on Primary venue.
/// `eq_basis_bps` is the persistent cross-venue equilibrium `(primary_mid / hedge_mid - 1) * 1e4`
/// (from `DualEwmaBasis`, or USDG/USDC FX fallback before EWMA warms up).
pub fn compute_entry_quote(
    primary_spec: &InstrumentSpec,
    primary_bbo: &MarketBbo,
    hedge_bbo: &MarketBbo,
    side: Side,
    offset_bps: f64,
    max_adverse_basis_bps: f64,
    extra_wear_widen_bps: f64,
    eq_basis_bps: f64,
) -> QuoteDecision {
    if !primary_bbo.is_valid() || !hedge_bbo.is_valid() {
        return QuoteDecision {
            price: 0.0,
            allowed: false,
            reason: "invalid_bbo".into(),
        };
    }

    let basis_mult = 1.0 + eq_basis_bps.clamp(-40.0, 40.0) / 10_000.0;
    let hedge_ref = match side {
        // Primary Buy will be hedged by Hedge Sell (reference hedge bid converted to primary eq)
        Side::Buy => hedge_bbo.bid * basis_mult,
        // Primary Sell will be hedged by Hedge Buy (reference hedge ask converted to primary eq)
        Side::Sell => hedge_bbo.ask * basis_mult,
    };

    let total_offset = (offset_bps + extra_wear_widen_bps).max(0.0);
    let raw_px = match side {
        Side::Buy => primary_bbo.bid * (1.0 - total_offset / 10_000.0),
        Side::Sell => primary_bbo.ask * (1.0 + total_offset / 10_000.0),
    };
    let px = clamp_post_only_price(primary_spec, primary_bbo, side, raw_px);

    // Adverse basis check: how much worse is our primary fill price vs hedge reference?
    let adverse_bps = match side {
        Side::Buy => (px / hedge_ref - 1.0) * 10_000.0,
        Side::Sell => (hedge_ref / px - 1.0) * 10_000.0,
    };

    if adverse_bps > max_adverse_basis_bps {
        // Pull quote back to the max acceptable basis level so it can only fill if price improves
        let capped_px = match side {
            Side::Buy => hedge_ref * (1.0 + max_adverse_basis_bps / 10_000.0),
            Side::Sell => hedge_ref * (1.0 - max_adverse_basis_bps / 10_000.0),
        };
        let safe_px = clamp_post_only_price(primary_spec, primary_bbo, side, capped_px);
        let gap_from_bbo_bps = match side {
            Side::Buy => (primary_bbo.bid - safe_px) / primary_bbo.bid * 10_000.0,
            Side::Sell => (safe_px - primary_bbo.ask) / primary_bbo.ask * 10_000.0,
        };
        // In strict positive-edge mode (`max_adverse_basis_bps < 0`), reject immediately if we
        // would have to sit > 2.5bp behind BBO so slots stay free for symbols with live positive edge!
        let max_gap = if max_adverse_basis_bps < 0.0 { 2.5 } else { 15.0 };
        if gap_from_bbo_bps > max_gap {
            return QuoteDecision {
                price: safe_px,
                allowed: false,
                reason: format!("adverse_basis_{:.2}bp", adverse_bps),
            };
        }
        return QuoteDecision {
            price: safe_px,
            allowed: true,
            reason: format!("basis_capped_{:.2}bp", adverse_bps),
        };
    }

    QuoteDecision {
        price: px,
        allowed: true,
        reason: format!("ok_basis_{:.2}bp", adverse_bps),
    }
}

/// Compute time-decaying PostOnly exit quote on Primary venue.
/// `elapsed_frac` = elapsed_hold / planned_hold (clamped 0..=1.5).
/// `eq_basis_bps` is the persistent cross-venue equilibrium `(primary_mid / hedge_mid - 1) * 1e4`
/// (from `DualEwmaBasis`, or USDG/USDC FX fallback before EWMA warms up).
/// Early in exit: demand `exit_start_edge_bps` (harvest basis reversion).
/// Later in exit: relax linearly down to `exit_end_edge_bps` to guarantee clean exit without IOC.
pub fn compute_exit_quote(
    primary_spec: &InstrumentSpec,
    primary_bbo: &MarketBbo,
    hedge_bbo: &MarketBbo,
    exit_side: Side,
    entry_basis_bps: f64,
    exit_start_edge_bps: f64,
    exit_end_edge_bps: f64,
    elapsed_frac: f64,
    eq_basis_bps: f64,
) -> QuoteDecision {
    if !primary_bbo.is_valid() || !hedge_bbo.is_valid() {
        return QuoteDecision {
            price: 0.0,
            allowed: false,
            reason: "invalid_bbo".into(),
        };
    }

    let eq_clamped = eq_basis_bps.clamp(-40.0, 40.0);
    let basis_mult = 1.0 + eq_clamped / 10_000.0;
    let t = elapsed_frac.clamp(0.0, 1.0);
    // Measure entry basis relative to the persistent cross-venue equilibrium so structural
    // offsets (e.g. Bulk<->Lighter -10bp or PopDEX USDT FX) are not truncated by the +/-4bp
    // sunk-cost clamp, while genuinely adverse entry slippage still caps at +/-4bp and decays
    // smoothly to 0 without deadlocking exit fills.
    let rel_entry_basis_bps = entry_basis_bps - eq_clamped;
    let anchor_bps = rel_entry_basis_bps.clamp(-4.0, 4.0) * (1.0 - t);

    // Reference hedge exit price converted into primary-equivalent fair units.
    let hedge_mid = hedge_bbo.mid() * basis_mult;
    let (target_px, reason) = if elapsed_frac >= 1.5 {
        // Late-stage exit: unconditionally join Primary BBO touch (still PostOnly maker!)
        // to guarantee fill even under persistent cross-venue basis.
        let touch = match exit_side {
            Side::Sell => primary_bbo.ask,
            Side::Buy => primary_bbo.bid,
        };
        (touch, "decay_join_bbo".to_string())
    } else {
        let base_edge = exit_start_edge_bps + t * (exit_end_edge_bps - exit_start_edge_bps);
        // Between elapsed_frac 1.0..1.5, gently relax below exit_end_edge_bps down to -3.0bp
        let extra_t = ((elapsed_frac - 1.0) / 0.5).clamp(0.0, 1.0);
        let floor_edge = exit_end_edge_bps.min(-3.0);
        let required_edge_bps = base_edge + extra_t * (floor_edge - base_edge);
        let px = match exit_side {
            Side::Sell => {
                let floor_px = hedge_mid * (1.0 + (anchor_bps + required_edge_bps) / 10_000.0);
                primary_bbo.ask.max(floor_px)
            }
            Side::Buy => {
                let cap_px = hedge_mid * (1.0 + (anchor_bps - required_edge_bps) / 10_000.0);
                primary_bbo.bid.min(cap_px)
            }
        };
        (px, format!("decay_edge_{:.2}bp", required_edge_bps))
    };

    let px = clamp_post_only_price(primary_spec, primary_bbo, exit_side, target_px);
    QuoteDecision {
        price: px,
        allowed: true,
        reason,
    }
}

/// Aggressive BBO PostOnly chase price on the Hedge venue (joins best bid/ask without crossing).
pub fn compute_chase_maker_price(
    hedge_spec: &InstrumentSpec,
    hedge_bbo: &MarketBbo,
    hedge_side: Side,
) -> f64 {
    let desired = match hedge_side {
        Side::Buy => (hedge_bbo.ask - hedge_spec.tick_size).max(hedge_bbo.bid),
        Side::Sell => (hedge_bbo.bid + hedge_spec.tick_size).min(hedge_bbo.ask),
    };
    clamp_post_only_price(hedge_spec, hedge_bbo, hedge_side, desired)
}

/// Protective IOC limit price with bounded slippage cap.
pub fn compute_ioc_price(
    spec: &InstrumentSpec,
    bbo: &MarketBbo,
    side: Side,
    slippage_bps: f64,
) -> f64 {
    let raw = match side {
        Side::Buy => bbo.ask * (1.0 + slippage_bps.max(2.0) / 10_000.0),
        Side::Sell => bbo.bid * (1.0 - slippage_bps.max(2.0) / 10_000.0),
    };
    round_price(spec, raw, side, false)
}

/// Check if the daily Volume Pacer allows starting a new cycle right now.
pub fn pacer_allows_new_cycle(
    task: &VolTaskConfig,
    today_target_vol_usd: f64,
    today_net_pnl_usd: f64,
    seconds_since_midnight_utc: u64,
) -> (bool, String) {
    // Hard daily burn check
    let today_loss = (-today_net_pnl_usd).max(0.0);
    if today_loss >= task.daily_burn_cap_usd {
        return (
            false,
            format!(
                "daily_burn_cap_reached (${:.2} >= ${:.2})",
                today_loss, task.daily_burn_cap_usd
            ),
        );
    }

    if task.daily_target_volume_usd <= 0.0 {
        return (true, "unpaced".into());
    }
    if today_target_vol_usd >= task.daily_target_volume_usd {
        return (
            false,
            format!(
                "daily_target_reached (${:.0} >= ${:.0})",
                today_target_vol_usd, task.daily_target_volume_usd
            ),
        );
    }

    // Allow a generous 15% + 2 cycles burst buffer ahead of linear time pace so basis-favorable windows aren't wasted.
    let day_frac = ((seconds_since_midnight_utc as f64) / 86_400.0).clamp(0.02, 1.0);
    let leg_mult = if task.count_hedge_as_target { 4.0 } else { 2.0 };
    let burst_usd = task.notional_per_cycle_usd * leg_mult * 2.0;
    let allowed_so_far = task.daily_target_volume_usd * (day_frac * 1.15).min(1.0) + burst_usd;
    if today_target_vol_usd > allowed_so_far {
        return (
            false,
            format!(
                "ahead_of_pace (${:.0} > ${:.0})",
                today_target_vol_usd, allowed_so_far
            ),
        );
    }

    (true, "ok".into())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewRequest {
    pub capital_usd: f64,
    pub primary_venue: VenueId,
    pub hedge_venue: VenueId,
    pub count_hedge_as_target: bool,
    pub mode: VolMode,
    #[serde(default)]
    pub asset_class: AssetClass,
    pub leverage: u32,
    pub daily_burn_budget_usd: f64,
    pub avg_hold_mins: f64,
    pub primary_maker_fee_bps: Option<f64>,
    pub hedge_maker_fee_bps: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreviewResponse {
    pub target_oi_usd: f64,
    pub recommended_notional_per_cycle_usd: f64,
    pub est_wear_low_bps: f64,
    pub est_wear_high_bps: f64,
    pub est_cpm_low_usd: f64,
    pub est_cpm_high_usd: f64,
    pub est_daily_volume_low_usd: f64,
    pub est_daily_volume_high_usd: f64,
    pub est_monthly_volume_mid_usd: f64,
    pub est_daily_burn_low_usd: f64,
    pub est_daily_burn_high_usd: f64,
    pub wear_warn_bps: f64,
    pub wear_halt_bps: f64,
    pub notes: Vec<String>,
}

pub fn preview_estimate(req: &PreviewRequest) -> PreviewResponse {
    let cap = req.capital_usd.max(100.0);
    let lev = (req.leverage.clamp(1, 6)) as f64;
    let single_leg_oi = (cap * 0.5) * lev;
    let target_oi = if req.count_hedge_as_target {
        single_leg_oi * 2.0
    } else {
        single_leg_oi
    };

    let p_fee = req.primary_maker_fee_bps.unwrap_or(match req.primary_venue {
        VenueId::Bulk | VenueId::Lighter | VenueId::LighterRh => 0.0,
        VenueId::Arcus if req.asset_class == AssetClass::UsEquity => 0.0,
        VenueId::Arcus => 1.5,
        VenueId::PopDex => 1.0,
        _ => 0.5,
    });
    let h_fee = req.hedge_maker_fee_bps.unwrap_or(match req.hedge_venue {
        VenueId::Bulk | VenueId::Lighter | VenueId::LighterRh => 0.0,
        VenueId::Arcus if req.asset_class == AssetClass::UsEquity => 0.0,
        VenueId::Arcus => 1.5,
        VenueId::PopDex => 1.0,
        _ => 0.5,
    });
    let active_mins_per_day = if req.asset_class == AssetClass::UsEquity {
        378.0 // Mon-Fri US Regular 09:30-15:48 ET
    } else {
        1440.0
    };

    let fee_per_target_vol = if req.mode == VolMode::SingleVenueMm {
        p_fee
    } else if req.count_hedge_as_target {
        0.5 * (p_fee + h_fee)
    } else {
        p_fee + h_fee
    };
    let (exec_lo, exec_hi) = match req.mode {
        VolMode::CrossMakerMaker => (0.5, 1.2),
        VolMode::CrossMakerTaker => (0.2, 0.9),
        VolMode::BasisHoldPair => (0.3, 1.0),
        VolMode::SingleVenueMm => (-0.4, 0.4),
    };
    let wear_lo = if req.mode == VolMode::SingleVenueMm {
        fee_per_target_vol + exec_lo
    } else {
        (fee_per_target_vol + exec_lo).max(0.2)
    };
    let wear_hi = (fee_per_target_vol + exec_hi).max(wear_lo + 0.4);
    let wear_mid = 0.5 * (wear_lo + wear_hi);

    // Turnover from hold duration vs daily burn cap
    let hold_mins = req.avg_hold_mins.clamp(5.0, 360.0);
    let cycles_per_day = (active_mins_per_day / (hold_mins * 1.25)).clamp(2.0, 60.0);
    let vol_per_cycle = if req.count_hedge_as_target {
        single_leg_oi * 4.0
    } else {
        single_leg_oi * 2.0
    };
    let turnover_vol = cycles_per_day * vol_per_cycle;
    let budget_vol_cap = if req.daily_burn_budget_usd > 0.0 {
        req.daily_burn_budget_usd / (wear_mid / 10_000.0)
    } else {
        turnover_vol
    };
    let effective_daily_mid = turnover_vol.min(budget_vol_cap);
    let daily_lo = effective_daily_mid * 0.8;
    let daily_hi = effective_daily_mid * 1.15;

    let mut notes = Vec::new();
    if req.mode == VolMode::SingleVenueMm {
        notes.push("M5 单所纯做市模式：锚定 Binance-F 公允价双边挂 PostOnly 吃点差 + 动态库存偏斜，在 0bp 通道上可实现极低磨损甚至正收益刷量。".into());
    } else if req.asset_class == AssetClass::UsEquity {
        notes.push("美股/RWA 零费通道：Arcus RWA Maker 0.00bp + Lighter-RH 0.00bp，仅美股常规时段 (09:30-15:48 ET) 自动开仓并做 USDG/USDC 汇率剥离。".into());
    } else if req.count_hedge_as_target {
        notes.push("双目标互刷模式：Bulk + Arcus 两边成交量与 OI 均计入目标，资金 OI 效率 200%。".into());
    } else {
        notes.push("0bp 对冲通道模式：对冲腿走 Lighter 零费率通道，单边磨损更低。".into());
    }
    if budget_vol_cap < turnover_vol {
        notes.push(format!(
            "已按日损耗预算 ${:.1}/天 自动限速，避免过度换手消耗本金。",
            req.daily_burn_budget_usd
        ));
    }

    PreviewResponse {
        target_oi_usd: target_oi,
        recommended_notional_per_cycle_usd: (single_leg_oi * 0.5).clamp(25.0, 2000.0),
        est_wear_low_bps: (wear_lo * 100.0).round() / 100.0,
        est_wear_high_bps: (wear_hi * 100.0).round() / 100.0,
        est_cpm_low_usd: (wear_lo * 100.0).round(),
        est_cpm_high_usd: (wear_hi * 100.0).round(),
        est_daily_volume_low_usd: daily_lo.round(),
        est_daily_volume_high_usd: daily_hi.round(),
        est_monthly_volume_mid_usd: (effective_daily_mid * 30.0).round(),
        est_daily_burn_low_usd: ((daily_lo * wear_lo / 10_000.0) * 100.0).round() / 100.0,
        est_daily_burn_high_usd: ((daily_hi * wear_hi / 10_000.0) * 100.0).round() / 100.0,
        wear_warn_bps: ((wear_hi + 0.5) * 10.0).round() / 10.0,
        wear_halt_bps: ((wear_hi + 1.5) * 10.0).round() / 10.0,
        notes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AttributionSummary, CyclePhase, CycleRecord};

    #[test]
    fn attribution_math_is_exact() {
        let cfg = VolTaskConfig {
            id: "t1".into(),
            name: "Bulk-Arcus ETH".into(),
            mode: VolMode::CrossMakerMaker,
            asset_class: AssetClass::Crypto,
            primary_venue: VenueId::Bulk,
            hedge_venue: VenueId::Arcus,
            count_hedge_as_target: true,
            symbols: vec!["ETH".into()],
            notional_per_cycle_usd: 300.0,
            size_jitter_pct: 0.2,
            daily_target_volume_usd: 50_000.0,
            daily_burn_cap_usd: 15.0,
            rolling_wear_warn_bps: 2.2,
            rolling_wear_halt_bps: 3.5,
            rolling_wear_window_usd: 10_000.0,
            hold_min_secs: 600,
            hold_max_secs: 1800,
            cooldown_min_secs: 30,
            cooldown_max_secs: 90,
            entry_offset_bps: 0.0,
            max_entry_adverse_basis_bps: 2.5,
            exit_start_edge_bps: 1.5,
            exit_end_edge_bps: -0.5,
            chase_timeout_ms: 2500,
            chase_adverse_bps: 2.0,
            toxic_jump_bps: 1.8,
            equity_jump_pull_bps: 4.5,
            eod_flatten_equity: true,
            ioc_slippage_bps: 25.0,
            max_order_age_secs: 120,
            direction_policy: DirectionPolicy::Auto,
            min_funding_carry_apr_pct: 0.0,
            carry_extend_hold_max_secs: 0,
            leverage: 4,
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
        };
        let mut c = CycleRecord::new("cyc-1".into(), &cfg, "ETH".into(), Side::Buy, 0.1, 900, 1000);
        // Primary Buy 0.1 @ 3000 (0 fee), Hedge Sell 0.1 @ 3000.3 (0.045 fee = 1.5bp)
        c.primary_entry_qty = 0.1;
        c.primary_entry_notional = 300.0;
        c.primary_fee_usd = 0.0;
        c.hedge_entry_qty = 0.1;
        c.hedge_entry_notional = 300.03;
        c.hedge_fee_usd = 0.045;
        c.entry_hedge_was_maker = true;
        // Exit: Primary Sell 0.1 @ 3010.0, Hedge Buy 0.1 @ 3010.2 (0.04515 fee)
        c.primary_exit_qty = 0.1;
        c.primary_exit_notional = 301.0;
        c.hedge_exit_qty = 0.1;
        c.hedge_exit_notional = 301.02;
        c.hedge_fee_usd += 0.04515;
        c.exit_hedge_was_maker = true;
        c.phase = CyclePhase::Settled;
        c.recompute_attribution(None);

        // Gross: Primary (+1.00) + Hedge (-0.99) = +0.01
        assert!((c.gross_spread_pnl_usd - 0.01).abs() < 1e-6);
        // Net: +0.01 - 0.09015 = -0.08015
        assert!((c.net_pnl_usd - (-0.08015)).abs() < 1e-6);
        // Target volume = 601.0 + 601.05 = 1202.05
        assert!((c.target_volume_usd - 1202.05).abs() < 1e-6);
        // Wear bps = (0.08015 / 1202.05) * 10000 = ~0.6668 bp!
        assert!(c.wear_bps > 0.65 && c.wear_bps < 0.68);
        assert!((c.cpm_usd_per_m - c.wear_bps * 100.0).abs() < 1e-6);

        let sum = AttributionSummary::from_cycles(&[c]);
        assert_eq!(sum.completed_cycles, 1);
        assert!((sum.chase_maker_rate_pct - 100.0).abs() < 1e-6);
    }

    #[test]
    fn time_decaying_exit_quote_relaxes_over_time() {
        let spec = InstrumentSpec {
            venue: VenueId::Bulk,
            symbol: "ETH".into(),
            venue_symbol: "ETH-USD".into(),
            market_id: 1,
            tick_size: 0.1,
            qty_step: 0.001,
            price_decimals: 1,
            size_decimals: 3,
            min_qty: 0.001,
            min_notional: 5.0,
            max_leverage: 20.0,
            maker_fee_bps: 0.0,
            taker_fee_bps: 3.0,
        };
        let bbo = MarketBbo {
            bid: 3000.0,
            ask: 3000.2,
            bid_size: 5.0,
            ask_size: 5.0,
            mark: 3000.1,
            funding_rate_hourly: 0.0,
            ts_ms: 1000,
        };
        let early = compute_exit_quote(&spec, &bbo, &bbo, Side::Sell, 0.0, 3.0, -0.5, 0.0, 0.0);
        let late = compute_exit_quote(&spec, &bbo, &bbo, Side::Sell, 0.0, 3.0, -0.5, 1.0, 0.0);
        assert!(early.price > late.price);
    }

    #[test]
    fn exit_quote_decays_sunk_entry_slippage_and_joins_bbo_without_deadlock() {
        let spec = InstrumentSpec {
            venue: VenueId::Arcus,
            symbol: "AMZN".into(),
            venue_symbol: "AMZN-USD".into(),
            market_id: 31,
            tick_size: 0.01,
            qty_step: 0.001,
            price_decimals: 2,
            size_decimals: 3,
            min_qty: 0.001,
            min_notional: 5.0,
            max_leverage: 10.0,
            maker_fee_bps: 0.0,
            taker_fee_bps: 0.0,
        };
        let p_bbo = MarketBbo {
            bid: 258.68,
            ask: 258.70,
            bid_size: 10.0,
            ask_size: 10.0,
            mark: 258.69,
            funding_rate_hourly: 0.0,
            ts_ms: 1000,
        };
        let h_bbo = MarketBbo {
            bid: 258.64,
            ask: 258.74,
            bid_size: 10.0,
            ask_size: 10.0,
            mark: 258.69,
            funding_rate_hourly: 0.0,
            ts_ms: 1000,
        };
        // Reproduce AMZN +12.62bp opening-bell entry slippage:
        // At t=0.0, anchor is capped at +4bp (not stuck +12.6bp above ask)
        let q0 = compute_exit_quote(&spec, &p_bbo, &h_bbo, Side::Sell, 12.62, 1.2, -0.3, 0.0, 0.0);
        assert!(q0.price < 258.90, "t=0 quote should be capped near +5.2bp, got {}", q0.price);
        // At t=1.0, sunk entry anchor decays to 0 -> joins Primary best ask (258.70)!
        let q1 = compute_exit_quote(&spec, &p_bbo, &h_bbo, Side::Sell, 12.62, 1.2, -0.3, 1.0, 0.0);
        assert!((q1.price - 258.70).abs() < 1e-6, "t=1 quote must join ask 258.70, got {}", q1.price);

        // Even under persistent adverse cross-venue basis (Primary ask 5bp below Hedge mid),
        // elapsed_frac >= 1.5 joins Primary ask directly so PostOnly can fill cleanly.
        let low_p_bbo = MarketBbo { bid: 258.54, ask: 258.56, ..p_bbo };
        let q15 = compute_exit_quote(&spec, &low_p_bbo, &h_bbo, Side::Sell, 12.62, 1.2, -0.3, 1.5, 0.0);
        assert!((q15.price - 258.56).abs() < 1e-6, "t=1.5 quote must join ask 258.56, got {}", q15.price);

        // Symmetric check for Buy exit after -12.62bp adverse Short Primary entry
        let qb1 = compute_exit_quote(&spec, &p_bbo, &h_bbo, Side::Buy, -12.62, 1.2, -0.3, 1.0, 0.0);
        assert!((qb1.price - 258.68).abs() < 1e-6, "t=1 Buy exit must join bid 258.68, got {}", qb1.price);
    }

    #[test]
    fn entry_quote_strips_persistent_cross_venue_basis() {
        let spec = InstrumentSpec {
            venue: VenueId::Bulk,
            symbol: "ETH".into(),
            venue_symbol: "ETH-USD".into(),
            market_id: 1,
            tick_size: 0.1,
            qty_step: 0.001,
            price_decimals: 1,
            size_decimals: 3,
            min_qty: 0.001,
            min_notional: 5.0,
            max_leverage: 20.0,
            maker_fee_bps: 0.0,
            taker_fee_bps: 3.0,
        };
        // Persistent -10bp offset: Bulk @ 2997.0 vs Lighter @ 3000.0
        let p_eq = MarketBbo {
            bid: 2996.9,
            ask: 2997.1,
            bid_size: 5.0,
            ask_size: 5.0,
            mark: 2997.0,
            funding_rate_hourly: 0.0,
            ts_ms: 1000,
        };
        let h_bbo = MarketBbo {
            bid: 2999.9,
            ask: 3000.1,
            bid_size: 5.0,
            ask_size: 5.0,
            mark: 3000.0,
            funding_rate_hourly: 0.0,
            ts_ms: 1000,
        };

        // 1) Sell entry at equilibrium: stripped basis sees ~0bp adverse and quotes right at ask + 0.4bp
        let q_sell = compute_entry_quote(&spec, &p_eq, &h_bbo, Side::Sell, 0.4, 2.0, 0.0, -10.0);
        assert!(q_sell.allowed);
        assert!(q_sell.reason.starts_with("ok_basis_"), "expected ok_basis, got {}", q_sell.reason);
        assert!((q_sell.price - 2997.2).abs() < 0.15, "sell should quote near 2997.2, got {}", q_sell.price);

        // 2) Buy entry when Bulk transiently spikes +5bp above its -10bp equilibrium (still -5bp raw!):
        //    Without stripping, raw -5bp looked "favorable"; WITH stripping (+5bp > 2bp), quote is pulled back!
        let p_rich = MarketBbo { bid: 2998.4, ask: 2998.6, mark: 2998.5, ..p_eq };
        let q_buy_rich = compute_entry_quote(&spec, &p_rich, &h_bbo, Side::Buy, 0.4, 2.0, 0.0, -10.0);
        assert!(q_buy_rich.allowed);
        assert!(q_buy_rich.reason.starts_with("basis_capped_"), "expected basis_capped, got {}", q_buy_rich.reason);
        assert!(q_buy_rich.price <= 2997.5 + 1e-6, "buy must pull back toward stripped cap ~2997.5, got {}", q_buy_rich.price);
    }

    #[test]
    fn exit_quote_strips_persistent_basis_on_both_sides() {
        let spec = InstrumentSpec {
            venue: VenueId::Bulk,
            symbol: "ETH".into(),
            venue_symbol: "ETH-USD".into(),
            market_id: 1,
            tick_size: 0.1,
            qty_step: 0.001,
            price_decimals: 1,
            size_decimals: 3,
            min_qty: 0.001,
            min_notional: 5.0,
            max_leverage: 20.0,
            maker_fee_bps: 0.0,
            taker_fee_bps: 3.0,
        };
        // Persistent -10bp offset: Bulk @ 2997.0 vs Lighter @ 3000.0
        let p_bbo = MarketBbo {
            bid: 2996.9,
            ask: 2997.1,
            bid_size: 5.0,
            ask_size: 5.0,
            mark: 2997.0,
            funding_rate_hourly: 0.0,
            ts_ms: 1000,
        };
        let h_bbo = MarketBbo {
            bid: 2999.9,
            ask: 3000.1,
            bid_size: 5.0,
            ask_size: 5.0,
            mark: 3000.0,
            funding_rate_hourly: 0.0,
            ts_ms: 1000,
        };

        // Entered at normal -10bp equilibrium:
        // Sell exit at t=0 should target ~2997.0 * (1 + 1.5bp) = 2997.45 (NOT stuck near 2999.25!)
        let q_sell_0 = compute_exit_quote(&spec, &p_bbo, &h_bbo, Side::Sell, -10.0, 1.5, 0.0, 0.0, -10.0);
        assert!(q_sell_0.price >= 2997.4 && q_sell_0.price <= 2997.6, "sell t=0 got {}", q_sell_0.price);
        // Sell exit at t=1.0 with exit_end_edge_bps=0.0 joins primary ask 2997.1 cleanly
        let q_sell_1 = compute_exit_quote(&spec, &p_bbo, &h_bbo, Side::Sell, -10.0, 1.5, 0.0, 1.0, -10.0);
        assert!((q_sell_1.price - 2997.1).abs() < 1e-6, "sell t=1 got {}", q_sell_1.price);

        // Buy exit at t=0 should target ~2997.0 * (1 - 1.5bp) = 2996.55 (harvesting +1.5bp edge instead of slamming bid!)
        let q_buy_0 = compute_exit_quote(&spec, &p_bbo, &h_bbo, Side::Buy, -10.0, 1.5, 0.0, 0.0, -10.0);
        assert!(q_buy_0.price >= 2996.4 && q_buy_0.price <= 2996.6, "buy t=0 got {}", q_buy_0.price);
        // Buy exit at t=1.0 joins primary bid 2996.9 cleanly
        let q_buy_1 = compute_exit_quote(&spec, &p_bbo, &h_bbo, Side::Buy, -10.0, 1.5, 0.0, 1.0, -10.0);
        assert!((q_buy_1.price - 2996.9).abs() < 1e-6, "buy t=1 got {}", q_buy_1.price);
    }

    #[test]
    fn carry_aligned_and_auto_respect_funding_with_healthy_margin() {
        let p_bbo = MarketBbo {
            bid: 100.0,
            ask: 100.1,
            bid_size: 10.0,
            ask_size: 10.0,
            mark: 100.05,
            funding_rate_hourly: 0.00005, // ~43.8% APR (longs pay -> Primary should SELL)
            ts_ms: 1000,
        };
        let h_bbo = MarketBbo {
            bid: 100.0,
            ask: 100.1,
            bid_size: 10.0,
            ask_size: 10.0,
            mark: 100.05,
            funding_rate_hourly: 0.00001, // ~8.8% APR
            ts_ms: 1000,
        };
        // Even with wide free-margin disparity (96% vs 35%), CarryAligned NEVER flips against funding!
        assert_eq!(
            choose_direction(DirectionPolicy::CarryAligned, Some(Side::Sell), &p_bbo, &h_bbo, 0.96, 0.35, 1),
            Side::Sell
        );
        // Auto respects funding when both venues have healthy free margin (>= 42%)
        assert_eq!(
            choose_direction(DirectionPolicy::Auto, Some(Side::Sell), &p_bbo, &h_bbo, 0.96, 0.55, 1),
            Side::Sell
        );
        // Auto only flips on margin skew when one venue is truly tight (< 42% free)
        assert_eq!(
            choose_direction(DirectionPolicy::Auto, Some(Side::Sell), &p_bbo, &h_bbo, 0.96, 0.35, 1),
            Side::Buy
        );
    }
}
