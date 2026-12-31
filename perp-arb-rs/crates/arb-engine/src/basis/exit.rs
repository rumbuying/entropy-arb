//! Task C — Exit observation: "Close Now vs Hold 1 Hour" valuation & KIOXIA partial-exit sizer (§04).
//!
//! Exact formulas & invariants:
//! - `X = S_exit_usd - L_exit_usd` (buying back short minus selling long; smaller `X` = better exit).
//! - `hold_delta_usd = q * (X_0 - X_h) + expected_wait_net_funding_usd + C_0 - C_h - opp_cost_usd`.
//! - Funding contribution reads each leg's actual next settlement timestamp & interval; if a discrete
//!   leg does NOT settle within the wait window, its contribution is strictly `0.0`.
//! - Candidate TP thresholds (e.g. 5 bp, 15 bp) and error buffer are recorded separately.
//! - Partial-exit ladder checks `[100%, 50%, 25%]` + `max_impact_qty` on the exact integer common-step
//!   grid, sweeping BOTH orderbooks independently per tier, rejecting any tier with excess impact,
//!   sub-minimum size, negative/insufficient profit, or untradeable residual tail!
//! - Emits at most ONE reduce recommendation per evaluation, or `Wait` with structured reasons and
//!   first-signal-to-fill wait duration per `(position_id, position_version)`.
//! - Never delays or overrides existing original exits or emergency guards.

use crate::basis::history::{ExecMode, ExecutionCostEstimate, ExitSpreadForecast};
use crate::basis::quote::{
    build_candidate_qty_grid, common_underlying_step, evaluate_pair_quote, PairQuoteContext,
    PairQuoteError, QuoteDirection,
};
use arb_core::{CarryBasisConfig, Side, VenueId};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

const HOURS_PER_YEAR: f64 = 8760.0;

/// Per-leg funding settlement schedule used to price the wait horizon accurately (§04).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct LegFundingSchedule {
    pub venue: VenueId,
    /// Annualized funding rate (%) where positive = longs pay shorts.
    pub live_apr_pct: f64,
    /// Discrete settlement cadence in hours (e.g. 1h for HL/Lighter/Arcus/PopDEX; 4h/8h on some symbols).
    pub interval_hours: u32,
    /// Next discrete settlement UTC timestamp in microseconds.
    pub next_settlement_ts_us: i64,
    /// True if venue accrues funding continuously rather than at discrete timestamps.
    pub is_continuous: bool,
}

impl LegFundingSchedule {
    /// Default top-of-hour 1h discrete schedule aligned to `now_us`.
    pub fn hourly_top_of_hour(venue: VenueId, live_apr_pct: f64, now_us: i64) -> Self {
        let sec = now_us / 1_000_000;
        let next_hr_s = ((sec / 3600) + 1) * 3600;
        Self {
            venue,
            live_apr_pct,
            interval_hours: 1,
            next_settlement_ts_us: next_hr_s * 1_000_000,
            is_continuous: false,
        }
    }
}

/// Compute expected net funding (USD, positive = net received by short-S / long-L)
/// over `(now_us, now_us + horizon_us]` using each leg's actual settlement schedule (§04).
pub fn expected_wait_net_funding_usd(
    qty: f64,
    ref_mid_usd: f64,
    now_us: i64,
    horizon_us: i64,
    short_sched: &LegFundingSchedule,
    long_sched: &LegFundingSchedule,
) -> (f64, u32, u32) {
    if !(qty > 0.0 && ref_mid_usd > 0.0 && horizon_us > 0) {
        return (0.0, 0, 0);
    }
    let notional = qty * ref_mid_usd;
    let end_us = now_us.saturating_add(horizon_us);

    let leg_contrib = |sched: &LegFundingSchedule, sign: f64| -> (f64, u32) {
        if !sched.live_apr_pct.is_finite() || sched.interval_hours == 0 {
            return (0.0, 0);
        }
        if sched.is_continuous {
            let horizon_h = horizon_us as f64 / 3_600_000_000.0;
            let usd = sign * notional * (sched.live_apr_pct / 100.0) * (horizon_h / HOURS_PER_YEAR);
            (usd, 1)
        } else {
            let step_us = (sched.interval_hours as i64) * 3_600_000_000;
            let mut t = sched.next_settlement_ts_us;
            let mut hits = 0u32;
            while t <= now_us && step_us > 0 {
                t = t.saturating_add(step_us);
            }
            while t > now_us && t <= end_us && step_us > 0 {
                hits += 1;
                t = t.saturating_add(step_us);
            }
            if hits == 0 {
                (0.0, 0)
            } else {
                let paid_h = (hits as f64) * (sched.interval_hours as f64);
                let usd = sign * notional * (sched.live_apr_pct / 100.0) * (paid_h / HOURS_PER_YEAR);
                (usd, hits)
            }
        }
    };

    // Short leg collects when rate > 0 (+1.0); long leg pays when rate > 0 (-1.0)
    let (s_usd, s_hits) = leg_contrib(short_sched, 1.0);
    let (l_usd, l_hits) = leg_contrib(long_sched, -1.0);
    (s_usd + l_usd, s_hits, l_hits)
}

/// Pure §04 hold-1h-vs-close-now delta calculation.
/// Negative `hold_delta_usd` means waiting is expected to earn LESS than closing now.
#[allow(clippy::too_many_arguments)]
pub fn compute_hold_delta_usd(
    qty: f64,
    x0_usd_per_unit: f64,
    xh_usd_per_unit: f64,
    expected_wait_funding_usd: f64,
    c0_usd: f64,
    ch_usd: f64,
    opportunity_cost_usd: f64,
) -> f64 {
    qty * (x0_usd_per_unit - xh_usd_per_unit) + expected_wait_funding_usd + c0_usd - ch_usd
        - opportunity_cost_usd
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ThresholdEval {
    pub threshold_bps: f64,
    pub error_buffer_bps: f64,
    pub reentry_cost_bps: f64,
    pub passed_p75: bool,
    pub passed_p50: bool,
    pub reject_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExitTierEval {
    pub tier_label: String,
    pub qty: f64,
    pub remaining_qty: f64,
    pub quote_ok: bool,
    pub short_vwap_usd: Option<f64>,
    pub long_vwap_usd: Option<f64>,
    pub short_impact_bps: Option<f64>,
    pub long_impact_bps: Option<f64>,
    pub exit_x_bps: Option<f64>,
    pub gross_basis_usd: Option<f64>,
    pub allocated_open_fee_usd: Option<f64>,
    pub exit_fee_usd: Option<f64>,
    pub net_basis_usd: Option<f64>,
    pub net_basis_bps: Option<f64>,
    pub allocated_funding_usd: Option<f64>,
    pub trade_net_pnl_usd: Option<f64>,
    pub expected_wait_funding_usd: Option<f64>,
    pub hold_delta_p50_usd: Option<f64>,
    pub hold_delta_p75_usd: Option<f64>,
    pub expected_realizable_usd: Option<f64>,
    pub threshold_evals: Vec<ThresholdEval>,
    pub qualified: bool,
    pub reject_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ExitObservationDecision {
    RecommendReduce {
        tier_label: String,
        qty: f64,
        remaining_qty: f64,
        expected_realizable_usd: f64,
        trade_net_pnl_usd: f64,
        net_basis_bps: f64,
        hold_delta_p75_usd: f64,
        triggered_threshold_bps: f64,
    },
    Wait {
        reason: String,
    },
}

/// Complete exit observation output for one position at one snapshot (§04 & §06).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExitObservationResult {
    pub symbol: String,
    pub short_venue: VenueId,
    pub long_venue: VenueId,
    pub strategy_pos_qty: f64,
    pub safe_reducible_cap_qty: f64,
    pub max_impact_feasible_qty: f64,
    pub forecast: ExitSpreadForecast,
    pub exec_cost: ExecutionCostEstimate,
    pub short_settlement_hits_in_horizon: u32,
    pub long_settlement_hits_in_horizon: u32,
    pub tiers: Vec<ExitTierEval>,
    pub original_decision: String,
    pub decision: ExitObservationDecision,
    pub first_signal_ts_us: Option<i64>,
    pub wait_secs_since_first_signal: f64,
}

#[derive(Debug, Clone)]
pub struct ExitPositionInput {
    pub position_id: String,
    pub position_version: u64,
    pub strategy_pos_qty: f64,
    pub short_reducible_qty: f64,
    pub long_reducible_qty: f64,
    pub open_reduce_orders_qty: f64,
    pub s0_usd: f64,
    pub l0_usd: f64,
    pub unamortized_open_fee_usd: f64,
    pub remaining_net_funding_usd: f64,
    pub cost_basis_known: bool,
    pub original_decision: String,
}

/// Tracks first-signal timestamp per `(position_id, position_version)` so repeated triggers on the
/// same position (e.g. KIOXIA 198x) are counted as a single cycle with exact wait duration (§01 & §04).
#[derive(Debug, Default)]
pub struct ExitSignalWaitTracker {
    first_signal_ts: HashMap<(String, u64), i64>,
}

impl ExitSignalWaitTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn observe(&mut self, position_id: &str, version: u64, has_signal: bool, now_us: i64) -> (Option<i64>, f64) {
        let key = (position_id.to_string(), version);
        if has_signal {
            let first = *self.first_signal_ts.entry(key).or_insert(now_us);
            let wait_s = (now_us - first).max(0) as f64 / 1e6;
            (Some(first), wait_s)
        } else {
            if let Some(&first) = self.first_signal_ts.get(&key) {
                (Some(first), (now_us - first).max(0) as f64 / 1e6)
            } else {
                (None, 0.0)
            }
        }
    }

    pub fn clear_position(&mut self, position_id: &str) {
        self.first_signal_ts.retain(|(pid, _), _| pid != position_id);
    }
}

fn quote_err_label(err: &PairQuoteError) -> String {
    match err {
        PairQuoteError::InvalidQty => "invalid_qty".into(),
        PairQuoteError::NonComparableContract => "non_comparable_contract".into(),
        PairQuoteError::StreamDown { venue } => format!("stream_down:{}", venue.as_str()),
        PairQuoteError::MissingSpec { venue } => format!("missing_spec:{}", venue.as_str()),
        PairQuoteError::FxStale { .. } => "fx_stale".into(),
        PairQuoteError::FxInvalid { .. } => "fx_invalid".into(),
        PairQuoteError::LegSkewExceeded { .. } => "leg_skew_exceeded".into(),
        PairQuoteError::ShortBookSweep { venue, error } => {
            format!("short_book:{}:{error:?}", venue.as_str())
        }
        PairQuoteError::LongBookSweep { venue, error } => {
            format!("long_book:{}:{error:?}", venue.as_str())
        }
    }
}

/// Pure KIOXIA-capable multi-tier exit evaluator (§04).
/// Evaluates `100%`, `50%`, `25%`, and `max_impact` independently on both books without ever
/// carrying over full-size edge to smaller sizes or leaving untradeable residual tails.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_exit_observation(
    cfg: &CarryBasisConfig,
    pos: &ExitPositionInput,
    quote_ctx: &PairQuoteContext<'_>,
    short_sched: &LegFundingSchedule,
    long_sched: &LegFundingSchedule,
    forecast: &ExitSpreadForecast,
    exec_cost: &ExecutionCostEstimate,
    opportunity_cost_usd: f64,
    fill_gap_active: bool,
    wait_tracker: Option<&mut ExitSignalWaitTracker>,
) -> ExitObservationResult {
    let safe_cap = pos
        .short_reducible_qty
        .min(pos.long_reducible_qty)
        .min(pos.strategy_pos_qty)
        .sub_floor(pos.open_reduce_orders_qty);

    let short_max_imp = quote_ctx
        .short_book
        .max_qty_within_impact(Side::Buy, cfg.max_exit_impact_bps)
        * quote_ctx.short_contract.multiplier;
    let long_max_imp = quote_ctx
        .long_book
        .max_qty_within_impact(Side::Sell, cfg.max_exit_impact_bps)
        * quote_ctx.long_contract.multiplier;
    let max_impact_feasible_qty = short_max_imp.min(long_max_imp);

    let make_wait = |reason: String,
                     tiers: Vec<ExitTierEval>,
                     s_hits: u32,
                     l_hits: u32,
                     tracker: Option<&mut ExitSignalWaitTracker>| {
        let (first_ts, wait_s) = tracker
            .map(|t| t.observe(&pos.position_id, pos.position_version, false, quote_ctx.now_us))
            .unwrap_or((None, 0.0));
        ExitObservationResult {
            symbol: quote_ctx.symbol.to_uppercase(),
            short_venue: quote_ctx.short_spec.venue,
            long_venue: quote_ctx.long_spec.venue,
            strategy_pos_qty: pos.strategy_pos_qty,
            safe_reducible_cap_qty: safe_cap,
            max_impact_feasible_qty,
            forecast: forecast.clone(),
            exec_cost: exec_cost.clone(),
            short_settlement_hits_in_horizon: s_hits,
            long_settlement_hits_in_horizon: l_hits,
            tiers,
            original_decision: pos.original_decision.clone(),
            decision: ExitObservationDecision::Wait { reason },
            first_signal_ts_us: first_ts,
            wait_secs_since_first_signal: wait_s,
        }
    };

    if fill_gap_active {
        return make_wait("fill_gap_paused".into(), Vec::new(), 0, 0, wait_tracker);
    }
    if !pos.cost_basis_known || !(pos.s0_usd > 0.0 && pos.l0_usd > 0.0) {
        return make_wait("cost_basis_unknown".into(), Vec::new(), 0, 0, wait_tracker);
    }
    if safe_cap <= 1e-12 {
        return make_wait("no_reducible_qty".into(), Vec::new(), 0, 0, wait_tracker);
    }
    let Some(common_step) = common_underlying_step(
        quote_ctx.short_spec,
        quote_ctx.short_contract.multiplier,
        quote_ctx.long_spec,
        quote_ctx.long_contract.multiplier,
    ) else {
        return make_wait("invalid_common_step".into(), Vec::new(), 0, 0, wait_tracker);
    };

    let candidates = build_candidate_qty_grid(
        safe_cap,
        &cfg.exit_sizes_pct,
        if max_impact_feasible_qty > 1e-12 {
            Some(max_impact_feasible_qty)
        } else {
            None
        },
        common_step,
    );
    if candidates.is_empty() {
        return make_wait("no_valid_step_tier".into(), Vec::new(), 0, 0, wait_tracker);
    }

    let horizon_us = (cfg.forecast_minutes.max(1) as i64) * 60 * 1_000_000;
    let open_mid = 0.5 * (pos.s0_usd + pos.l0_usd);
    let mut tiers = Vec::with_capacity(candidates.len());
    let mut best_s_hits = 0u32;
    let mut best_l_hits = 0u32;

    // Effective fill probability for ranking qualified tiers by expected realizable USD profit
    let fill_prob = match exec_cost.exec_mode {
        ExecMode::DualTaker => exec_cost.fill_prob_conservative.max(0.90),
        ExecMode::MakerHedge => {
            if exec_cost.fills > 0 {
                exec_cost.fill_prob_conservative.clamp(0.05, 1.0)
            } else {
                // Unobserved maker queue: conservative ranking weight
                0.25
            }
        }
    };

    let mut best_pick: Option<(f64, ExitObservationDecision)> = None;

    for (tier_label, q) in candidates {
        let rem = (pos.strategy_pos_qty - q).max(0.0);
        let q_res = evaluate_pair_quote(quote_ctx, QuoteDirection::Exit, q);
        let pq = match q_res {
            Ok(v) => v,
            Err(err) => {
                tiers.push(ExitTierEval {
                    tier_label,
                    qty: q,
                    remaining_qty: rem,
                    quote_ok: false,
                    short_vwap_usd: None,
                    long_vwap_usd: None,
                    short_impact_bps: None,
                    long_impact_bps: None,
                    exit_x_bps: None,
                    gross_basis_usd: None,
                    allocated_open_fee_usd: None,
                    exit_fee_usd: None,
                    net_basis_usd: None,
                    net_basis_bps: None,
                    allocated_funding_usd: None,
                    trade_net_pnl_usd: None,
                    expected_wait_funding_usd: None,
                    hold_delta_p50_usd: None,
                    hold_delta_p75_usd: None,
                    expected_realizable_usd: None,
                    threshold_evals: Vec::new(),
                    qualified: false,
                    reject_reason: Some(quote_err_label(&err)),
                });
                continue;
            }
        };

        let s_raw_q = q / quote_ctx.short_contract.multiplier;
        let l_raw_q = q / quote_ctx.long_contract.multiplier;
        let s_ntl_quote = q * pq.short_px_usd / pq.short_fx.max(1e-9);
        let l_ntl_quote = q * pq.long_px_usd / pq.long_fx.max(1e-9);

        let mut hard_reject: Option<String> = None;
        if s_raw_q + 1e-12 < quote_ctx.short_spec.min_base
            || l_raw_q + 1e-12 < quote_ctx.long_spec.min_base
        {
            hard_reject = Some("below_min_base".into());
        } else if s_ntl_quote + 1e-9 < quote_ctx.short_spec.min_notional
            || l_ntl_quote + 1e-9 < quote_ctx.long_spec.min_notional
        {
            hard_reject = Some("below_min_notional".into());
        } else if pq.short_sweep.impact_bps > cfg.max_exit_impact_bps + 1e-9
            || pq.long_sweep.impact_bps > cfg.max_exit_impact_bps + 1e-9
        {
            hard_reject = Some(format!(
                "impact_exceeded(s={:.2}bp,l={:.2}bp>{:.1}bp)",
                pq.short_sweep.impact_bps, pq.long_sweep.impact_bps, cfg.max_exit_impact_bps
            ));
        } else if rem > 1e-9 {
            // Tail check: NEVER leave an untradeable residual tail on either venue (§04 item 2)!
            let rem_s_raw = rem / quote_ctx.short_contract.multiplier;
            let rem_l_raw = rem / quote_ctx.long_contract.multiplier;
            let rem_s_ntl = rem * pq.short_px_usd / pq.short_fx.max(1e-9);
            let rem_l_ntl = rem * pq.long_px_usd / pq.long_fx.max(1e-9);
            if rem_s_raw + 1e-12 < quote_ctx.short_spec.min_base
                || rem_l_raw + 1e-12 < quote_ctx.long_spec.min_base
                || rem_s_ntl + 1e-9 < quote_ctx.short_spec.min_notional
                || rem_l_ntl + 1e-9 < quote_ctx.long_spec.min_notional
            {
                hard_reject = Some("untradeable_residual_tail".into());
            }
        }

        // Exact §02 realized economics for this specific tier `q`
        let frac = if rem <= 1e-9 {
            1.0
        } else {
            (q / pos.strategy_pos_qty.max(1e-12)).clamp(0.0, 1.0)
        };
        let gross_basis_usd = q * ((pos.s0_usd - pq.short_px_usd) + (pq.long_px_usd - pos.l0_usd));
        let alloc_open_fee_usd = pos.unamortized_open_fee_usd * frac;
        let exit_fee_usd = pq.est_two_leg_fee_usd;
        let net_basis_usd = gross_basis_usd - alloc_open_fee_usd - exit_fee_usd;
        let alloc_funding_usd = pos.remaining_net_funding_usd * frac;
        let trade_net_pnl_usd = net_basis_usd + alloc_funding_usd;
        let open_ref_notional_usd = q * open_mid;
        let net_basis_bps = if open_ref_notional_usd > 1e-12 {
            net_basis_usd / open_ref_notional_usd * 10_000.0
        } else {
            0.0
        };

        let cur_mid = 0.5 * (pq.short_px_usd + pq.long_px_usd);
        let (wait_funding_usd, s_hits, l_hits) = expected_wait_net_funding_usd(
            q,
            cur_mid,
            quote_ctx.now_us,
            horizon_us,
            short_sched,
            long_sched,
        );
        best_s_hits = s_hits;
        best_l_hits = l_hits;

        let extra_exec_usd = open_ref_notional_usd * (exec_cost.extra_slippage_bps / 1e4);
        let c0_usd = exit_fee_usd + extra_exec_usd;
        let ch_usd = exit_fee_usd + extra_exec_usd; // symmetric future exit cost baseline
        let opp_usd = opportunity_cost_usd * frac;

        let (hold_delta_p50, hold_delta_p75, forecast_err) = match forecast {
            ExitSpreadForecast::Ready {
                p50_exit_x_bps,
                p75_exit_x_bps,
                ..
            } => {
                let x0_usd = pq.spread_diff_usd_per_unit;
                let xh_p50 = cur_mid * (*p50_exit_x_bps / 1e4);
                let xh_p75 = cur_mid * (*p75_exit_x_bps / 1e4);
                let hd50 = compute_hold_delta_usd(
                    q,
                    x0_usd,
                    xh_p50,
                    wait_funding_usd,
                    c0_usd,
                    ch_usd,
                    opp_usd,
                );
                let hd75 = compute_hold_delta_usd(
                    q,
                    x0_usd,
                    xh_p75,
                    wait_funding_usd,
                    c0_usd,
                    ch_usd,
                    opp_usd,
                );
                (Some(hd50), Some(hd75), None)
            }
            ExitSpreadForecast::InsufficientHistory { .. } => {
                (None, None, Some("insufficient_history".to_string()))
            }
        };

        let reentry_bps = if cfg.apply_reentry_cost {
            cfg.reentry_cost_bps.max(0.0)
        } else {
            0.0
        };
        let err_buf_usd = open_ref_notional_usd * (cfg.exit_error_buffer_bps.max(0.0) / 1e4);
        let mut threshold_evals = Vec::with_capacity(cfg.exit_tp_thresholds_bps.len());
        let mut passed_primary_threshold: Option<f64> = None;

        for &th_bps in &cfg.exit_tp_thresholds_bps {
            let req_bps = th_bps + reentry_bps;
            let (passed_p75, passed_p50, reason) = if let Some(ref hr) = hard_reject {
                (false, false, Some(hr.clone()))
            } else if let Some(ref fe) = forecast_err {
                (false, false, Some(fe.clone()))
            } else if trade_net_pnl_usd <= 0.0 {
                (false, false, Some("trade_net_pnl_non_positive".into()))
            } else if net_basis_bps < req_bps {
                (
                    false,
                    false,
                    Some(format!("net_basis<{:.1}bp", req_bps)),
                )
            } else {
                let p75_ok = hold_delta_p75.map(|hd| hd < -err_buf_usd).unwrap_or(false);
                let p50_ok = hold_delta_p50.map(|hd| hd < -err_buf_usd).unwrap_or(false);
                let r = if p75_ok {
                    None
                } else {
                    Some("hold_delta_above_neg_buffer".into())
                };
                (p75_ok, p50_ok, r)
            };
            if passed_p75 && passed_primary_threshold.is_none() {
                passed_primary_threshold = Some(th_bps);
            }
            threshold_evals.push(ThresholdEval {
                threshold_bps: th_bps,
                error_buffer_bps: cfg.exit_error_buffer_bps,
                reentry_cost_bps: reentry_bps,
                passed_p75,
                passed_p50,
                reject_reason: reason,
            });
        }

        let qualified = hard_reject.is_none() && passed_primary_threshold.is_some();
        let partial_risk_usd = (1.0 - fill_prob) * (open_ref_notional_usd * exec_cost.cancel_cost_bps / 1e4);
        let expected_realizable_usd = trade_net_pnl_usd * fill_prob - partial_risk_usd;

        let tier_reject = if qualified {
            None
        } else {
            hard_reject
                .or(forecast_err)
                .or_else(|| {
                    threshold_evals
                        .first()
                        .and_then(|t| t.reject_reason.clone())
                })
                .or_else(|| Some("not_qualified".into()))
        };

        if qualified {
            if let (Some(hd75), Some(trig_th)) = (hold_delta_p75, passed_primary_threshold) {
                let better = best_pick
                    .as_ref()
                    .map(|(prev_usd, _)| expected_realizable_usd > *prev_usd)
                    .unwrap_or(true);
                if better {
                    best_pick = Some((
                        expected_realizable_usd,
                        ExitObservationDecision::RecommendReduce {
                            tier_label: tier_label.clone(),
                            qty: q,
                            remaining_qty: rem,
                            expected_realizable_usd,
                            trade_net_pnl_usd,
                            net_basis_bps,
                            hold_delta_p75_usd: hd75,
                            triggered_threshold_bps: trig_th,
                        },
                    ));
                }
            }
        }

        tiers.push(ExitTierEval {
            tier_label,
            qty: q,
            remaining_qty: rem,
            quote_ok: true,
            short_vwap_usd: Some(pq.short_px_usd),
            long_vwap_usd: Some(pq.long_px_usd),
            short_impact_bps: Some(pq.short_sweep.impact_bps),
            long_impact_bps: Some(pq.long_sweep.impact_bps),
            exit_x_bps: Some(pq.exit_x_bps),
            gross_basis_usd: Some(gross_basis_usd),
            allocated_open_fee_usd: Some(alloc_open_fee_usd),
            exit_fee_usd: Some(exit_fee_usd),
            net_basis_usd: Some(net_basis_usd),
            net_basis_bps: Some(net_basis_bps),
            allocated_funding_usd: Some(alloc_funding_usd),
            trade_net_pnl_usd: Some(trade_net_pnl_usd),
            expected_wait_funding_usd: Some(wait_funding_usd),
            hold_delta_p50_usd: hold_delta_p50,
            hold_delta_p75_usd: hold_delta_p75,
            expected_realizable_usd: Some(expected_realizable_usd),
            threshold_evals,
            qualified,
            reject_reason: tier_reject,
        });
    }

    let (decision, has_signal) = match best_pick {
        Some((_, rec)) => (rec, true),
        None => {
            let reason = tiers
                .first()
                .and_then(|t| t.reject_reason.clone())
                .unwrap_or_else(|| "no_qualified_tier".into());
            (ExitObservationDecision::Wait { reason }, false)
        }
    };

    let (first_ts, wait_s) = wait_tracker
        .map(|t| t.observe(&pos.position_id, pos.position_version, has_signal, quote_ctx.now_us))
        .unwrap_or((None, 0.0));

    ExitObservationResult {
        symbol: quote_ctx.symbol.to_uppercase(),
        short_venue: quote_ctx.short_spec.venue,
        long_venue: quote_ctx.long_spec.venue,
        strategy_pos_qty: pos.strategy_pos_qty,
        safe_reducible_cap_qty: safe_cap,
        max_impact_feasible_qty,
        forecast: forecast.clone(),
        exec_cost: exec_cost.clone(),
        short_settlement_hits_in_horizon: best_s_hits,
        long_settlement_hits_in_horizon: best_l_hits,
        tiers,
        original_decision: pos.original_decision.clone(),
        decision,
        first_signal_ts_us: first_ts,
        wait_secs_since_first_signal: wait_s,
    }
}

trait SubFloorExt {
    fn sub_floor(self, rhs: f64) -> f64;
}

impl SubFloorExt for f64 {
    #[inline]
    fn sub_floor(self, rhs: f64) -> f64 {
        (self - rhs.max(0.0)).max(0.0)
    }
}
