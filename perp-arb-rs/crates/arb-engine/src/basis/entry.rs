//! Task D — Entry second-score observation & decision-point re-checks (§03).
//!
//! Core guarantees:
//! - Gives existing Mode A candidates a second score without altering original scoring or orders.
//! - Exact §03 formula evaluated at the ACTUAL target quantity `q` (forbids using small-size BBO
//!   to evaluate full position size!):
//!     `expected_net_usd = q * (exec_entry_spread_usd - forecast_exit_x_usd)`
//!                       `+ expected_hold_net_funding_usd - four_leg_fees_usd - extra_exec_slippage_usd`
//! - Re-checked at all decision points:
//!   - `CandidateRank` / `PostRiskScale`
//!   - `PreMakerPlace` / `PreMakerRequote` / `PreTakerFallback`
//!   - `FirstLegFilled` -> ALWAYS returns `ProceedHedge` (profitability check NEVER blocks hedging!)

use crate::basis::exit::{expected_wait_net_funding_usd, LegFundingSchedule};
use crate::basis::history::{ExecutionCostEstimate, ExitSpreadForecast};
use crate::basis::quote::{evaluate_pair_quote, PairQuoteContext, PairQuoteError, QuoteDirection};
use arb_core::{CarryBasisConfig, VenueId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryDecisionPoint {
    CandidateRank,
    PostRiskScale,
    PreMakerPlace,
    PreMakerRequote,
    PreTakerFallback,
    FirstLegFilled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum EntryShadowAction {
    /// Second score is positive under conservative forecast (or original action proceeds).
    Proceed,
    /// Second score / quote check would skip or cancel BEFORE any fill occurs.
    WouldSkipOrCancel { reason: String },
    /// First leg already filled: MUST proceed to original hedge / rollback unconditionally (§03).
    ProceedHedge {
        matched_qty: f64,
        unhedged_exposure_qty: f64,
        reserved_hedge_budget_usd: f64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EntrySecondScoreResult {
    pub decision_point: EntryDecisionPoint,
    pub symbol: String,
    pub short_venue: VenueId,
    pub long_venue: VenueId,
    pub is_topup: bool,
    pub target_qty: f64,
    pub original_eligible: bool,
    pub original_reason: String,
    pub exec_cost: ExecutionCostEstimate,
    pub forecast: ExitSpreadForecast,
    pub short_entry_vwap_usd: Option<f64>,
    pub long_entry_vwap_usd: Option<f64>,
    pub short_impact_bps: Option<f64>,
    pub long_impact_bps: Option<f64>,
    pub exec_entry_spread_bps: Option<f64>,
    pub expected_hold_funding_usd: Option<f64>,
    pub est_four_leg_fees_usd: Option<f64>,
    pub extra_exec_slippage_usd: Option<f64>,
    pub expected_net_p50_usd: Option<f64>,
    pub expected_net_p50_bps: Option<f64>,
    pub expected_net_p75_usd: Option<f64>,
    pub expected_net_p75_bps: Option<f64>,
    /// Pure spread-convergence component (bps) at P75 exit forecast, excluding carry funding & fees.
    #[serde(default)]
    pub price_edge_p75_bps: Option<f64>,
    /// Carry holding horizon (hours) used to compute `expected_hold_funding_usd`.
    #[serde(default)]
    pub eval_hold_hours: f64,
    pub shadow_action: EntryShadowAction,
}

/// First-leg-filled context guaranteeing profit conditions never block hedging/rollback (§03).
#[derive(Debug, Clone, Copy)]
pub struct FirstLegFillContext {
    pub matched_qty: f64,
    pub unhedged_exposure_qty: f64,
    pub reserved_hedge_budget_usd: f64,
}

/// Pure §03 entry second-score calculation at a specific decision point and actual underlying `qty`.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_entry_second_score(
    cfg: &CarryBasisConfig,
    decision_point: EntryDecisionPoint,
    is_topup: bool,
    target_qty: f64,
    original_eligible: bool,
    original_reason: &str,
    quote_ctx: &PairQuoteContext<'_>,
    short_sched: &LegFundingSchedule,
    long_sched: &LegFundingSchedule,
    forecast: &ExitSpreadForecast,
    exec_cost: &ExecutionCostEstimate,
    quote_valid_until_us: Option<i64>,
    fill_gap_active: bool,
    first_leg_fill: Option<FirstLegFillContext>,
) -> EntrySecondScoreResult {
    // Rule 3 (§03 table): Once first leg has filled, NEVER block hedging or rollback!
    if decision_point == EntryDecisionPoint::FirstLegFilled {
        let fc = first_leg_fill.unwrap_or(FirstLegFillContext {
            matched_qty: 0.0,
            unhedged_exposure_qty: target_qty,
            reserved_hedge_budget_usd: 0.0,
        });
        return EntrySecondScoreResult {
            decision_point,
            symbol: quote_ctx.symbol.to_uppercase(),
            short_venue: quote_ctx.short_spec.venue,
            long_venue: quote_ctx.long_spec.venue,
            is_topup,
            target_qty,
            original_eligible,
            original_reason: original_reason.to_string(),
            exec_cost: exec_cost.clone(),
            forecast: forecast.clone(),
            short_entry_vwap_usd: None,
            long_entry_vwap_usd: None,
            short_impact_bps: None,
            long_impact_bps: None,
            exec_entry_spread_bps: None,
            expected_hold_funding_usd: None,
            est_four_leg_fees_usd: None,
            extra_exec_slippage_usd: None,
            expected_net_p50_usd: None,
            expected_net_p50_bps: None,
            expected_net_p75_usd: None,
            expected_net_p75_bps: None,
            price_edge_p75_bps: None,
            eval_hold_hours: 0.0,
            shadow_action: EntryShadowAction::ProceedHedge {
                matched_qty: fc.matched_qty,
                unhedged_exposure_qty: fc.unhedged_exposure_qty,
                reserved_hedge_budget_usd: fc.reserved_hedge_budget_usd,
            },
        };
    }

    let make_skip = |reason: String| EntrySecondScoreResult {
        decision_point,
        symbol: quote_ctx.symbol.to_uppercase(),
        short_venue: quote_ctx.short_spec.venue,
        long_venue: quote_ctx.long_spec.venue,
        is_topup,
        target_qty,
        original_eligible,
        original_reason: original_reason.to_string(),
        exec_cost: exec_cost.clone(),
        forecast: forecast.clone(),
        short_entry_vwap_usd: None,
        long_entry_vwap_usd: None,
        short_impact_bps: None,
        long_impact_bps: None,
        exec_entry_spread_bps: None,
        expected_hold_funding_usd: None,
        est_four_leg_fees_usd: None,
        extra_exec_slippage_usd: None,
        expected_net_p50_usd: None,
        expected_net_p50_bps: None,
        expected_net_p75_usd: None,
        expected_net_p75_bps: None,
        price_edge_p75_bps: None,
        eval_hold_hours: cfg.entry_eval_hold_hours.max(cfg.forecast_minutes as f64 / 60.0),
        shadow_action: EntryShadowAction::WouldSkipOrCancel { reason },
    };

    if fill_gap_active {
        return make_skip("fill_gap_paused".into());
    }
    if let Some(valid_until) = quote_valid_until_us {
        if quote_ctx.now_us > valid_until {
            return make_skip("quote_expired".into());
        }
    }

    let pq = match evaluate_pair_quote(quote_ctx, QuoteDirection::Entry, target_qty) {
        Ok(v) => v,
        Err(err) => {
            let reason = match err {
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
            };
            return make_skip(reason);
        }
    };

    let ref_mid = 0.5 * (pq.short_px_usd + pq.long_px_usd);
    let notional_usd = target_qty * ref_mid;
    // Credit expected net funding over the carry evaluation hold horizon (default 24h, >= forecast_minutes)
    // instead of amortizing all 4 legs of roundtrip fees over only 1 hour of funding!
    let eval_hold_hours = cfg
        .entry_eval_hold_hours
        .max(cfg.forecast_minutes.max(1) as f64 / 60.0);
    let horizon_us = (eval_hold_hours * 3_600_000_000.0).round() as i64;
    let (hold_funding_usd, _, _) = expected_wait_net_funding_usd(
        target_qty,
        ref_mid,
        quote_ctx.now_us,
        horizon_us,
        short_sched,
        long_sched,
    );
    // Four-leg roundtrip fees = 2 * two-leg entry fee estimate
    let four_leg_fees_usd = 2.0 * pq.est_two_leg_fee_usd;
    let extra_slip_usd = notional_usd * (exec_cost.extra_slippage_bps.max(0.0) / 1e4);

    let (p50_usd, p50_bps, p75_usd, p75_bps, price_p75_bps, action) = match forecast {
        ExitSpreadForecast::Ready {
            p50_exit_x_bps,
            p75_exit_x_bps,
            ..
        } => {
            let xh_p50_usd = ref_mid * (*p50_exit_x_bps / 1e4);
            let xh_p75_usd = ref_mid * (*p75_exit_x_bps / 1e4);
            let price_p75 = if ref_mid > 1e-12 {
                (pq.spread_diff_usd_per_unit - xh_p75_usd) / ref_mid * 1e4
            } else {
                0.0
            };
            let net_p50 = target_qty * (pq.spread_diff_usd_per_unit - xh_p50_usd)
                + hold_funding_usd
                - four_leg_fees_usd
                - extra_slip_usd;
            let net_p75 = target_qty * (pq.spread_diff_usd_per_unit - xh_p75_usd)
                + hold_funding_usd
                - four_leg_fees_usd
                - extra_slip_usd;
            let bps_p50 = if notional_usd > 1e-12 {
                net_p50 / notional_usd * 1e4
            } else {
                0.0
            };
            let bps_p75 = if notional_usd > 1e-12 {
                net_p75 / notional_usd * 1e4
            } else {
                0.0
            };
            let act = if !original_eligible {
                EntryShadowAction::WouldSkipOrCancel {
                    reason: format!("original_ineligible:{original_reason}"),
                }
            } else if net_p75 > 0.0 {
                EntryShadowAction::Proceed
            } else {
                EntryShadowAction::WouldSkipOrCancel {
                    reason: format!("second_score_p75_non_positive({bps_p75:+.2}bp)"),
                }
            };
            (
                Some(net_p50),
                Some(bps_p50),
                Some(net_p75),
                Some(bps_p75),
                Some(price_p75),
                act,
            )
        }
        ExitSpreadForecast::InsufficientHistory { .. } => (
            None,
            None,
            None,
            None,
            None,
            EntryShadowAction::WouldSkipOrCancel {
                reason: "insufficient_history".into(),
            },
        ),
    };

    EntrySecondScoreResult {
        decision_point,
        symbol: quote_ctx.symbol.to_uppercase(),
        short_venue: quote_ctx.short_spec.venue,
        long_venue: quote_ctx.long_spec.venue,
        is_topup,
        target_qty,
        original_eligible,
        original_reason: original_reason.to_string(),
        exec_cost: exec_cost.clone(),
        forecast: forecast.clone(),
        short_entry_vwap_usd: Some(pq.short_px_usd),
        long_entry_vwap_usd: Some(pq.long_px_usd),
        short_impact_bps: Some(pq.short_sweep.impact_bps),
        long_impact_bps: Some(pq.long_sweep.impact_bps),
        exec_entry_spread_bps: Some(pq.spread_bps),
        expected_hold_funding_usd: Some(hold_funding_usd),
        est_four_leg_fees_usd: Some(four_leg_fees_usd),
        extra_exec_slippage_usd: Some(extra_slip_usd),
        expected_net_p50_usd: p50_usd,
        expected_net_p50_bps: p50_bps,
        expected_net_p75_usd: p75_usd,
        expected_net_p75_bps: p75_bps,
        price_edge_p75_bps: price_p75_bps,
        eval_hold_hours,
        shadow_action: action,
    }
}
