//! Task B — Pure cross-venue orderbook depth valuation & integer common-step grid (§03 & §04).
//!
//! Guarantees:
//! - Both legs are always swept for the EXACT same underlying quantity `q`.
//! - Explicitly fails on stream down, stale book, crossed book, leg timestamp skew, stale FX,
//!   missing spec, non-comparable contracts, or insufficient depth — never falls back to BBO!
//! - Candidate sizing tiers use exact integer lot arithmetic (`lcm` of scaled steps) after
//!   unifying contract multipliers, deduplicated and floored.

use crate::basis::ledger::{FeeSource, LegContractSpec};
use arb_core::{BookDepthSnapshot, BookSweepError, BookSweepQuote, InstrumentSpec, Side, VenueId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuoteDirection {
    /// Entry: sell Short venue `S` (hit bids), buy Long venue `L` (lift asks).
    Entry,
    /// Exit: buy back Short venue `S` (lift asks), sell Long venue `L` (hit bids).
    Exit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum PairQuoteError {
    InvalidQty,
    NonComparableContract,
    StreamDown { venue: VenueId },
    MissingSpec { venue: VenueId },
    FxStale { age_ms: i64, max_ms: i64 },
    FxInvalid { fx: f64 },
    LegSkewExceeded { skew_ms: i64, max_skew_ms: i64 },
    ShortBookSweep { venue: VenueId, error: BookSweepError },
    LongBookSweep { venue: VenueId, error: BookSweepError },
}

/// Complete executable two-leg valuation for an exact underlying quantity `q`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairExecutableQuote {
    pub symbol: String,
    pub short_venue: VenueId,
    pub long_venue: VenueId,
    pub direction: QuoteDirection,
    pub underlying_qty: f64,
    pub short_sweep: BookSweepQuote,
    pub long_sweep: BookSweepQuote,
    pub short_px_usd: f64,
    pub long_px_usd: f64,
    /// For Entry: `S_entry_usd - L_entry_usd` (positive = favorable).
    /// For Exit:  `X = S_exit_usd - L_exit_usd` (smaller / negative = more favorable, matching §04).
    pub spread_diff_usd_per_unit: f64,
    /// For Entry: `(S_entry_usd / L_entry_usd - 1) * 1e4`.
    /// For Exit:  `((L_exit_usd - S_exit_usd) / ref_mid) * 1e4` (positive = favorable exit spread).
    pub spread_bps: f64,
    /// Exit cost `X_bps = (S_exit_usd - L_exit_usd) / ref_mid * 1e4` (smaller = better exit).
    pub exit_x_bps: f64,
    pub short_age_ms: i64,
    pub long_age_ms: i64,
    pub leg_skew_ms: i64,
    pub short_fx: f64,
    pub long_fx: f64,
    pub short_fee_bps: f64,
    pub long_fee_bps: f64,
    pub est_two_leg_fee_usd: f64,
    pub fee_source: FeeSource,
}

#[derive(Debug, Clone)]
pub struct PairQuoteContext<'a> {
    pub symbol: &'a str,
    pub short_spec: &'a InstrumentSpec,
    pub long_spec: &'a InstrumentSpec,
    pub short_contract: &'a LegContractSpec,
    pub long_contract: &'a LegContractSpec,
    pub short_book: &'a BookDepthSnapshot,
    pub long_book: &'a BookDepthSnapshot,
    pub short_stream_ok: bool,
    pub long_stream_ok: bool,
    pub usdt_usd_rate: f64,
    pub fx_updated_ts_us: i64,
    pub now_us: i64,
    pub book_stale_ms: i64,
    pub max_leg_skew_ms: i64,
    pub fx_stale_ms: i64,
    pub short_fee_bps: f64,
    pub long_fee_bps: f64,
    pub fee_source: FeeSource,
}

fn resolve_venue_fx(
    venue: VenueId,
    usdt_usd_rate: f64,
    fx_updated_ts_us: i64,
    now_us: i64,
    fx_stale_ms: i64,
) -> Result<f64, PairQuoteError> {
    if venue == VenueId::PopDex {
        if !(usdt_usd_rate.is_finite() && (0.90..=1.10).contains(&usdt_usd_rate)) {
            return Err(PairQuoteError::FxInvalid { fx: usdt_usd_rate });
        }
        if fx_stale_ms > 0 {
            let age_ms = now_us.saturating_sub(fx_updated_ts_us) / 1000;
            if fx_updated_ts_us <= 0 || age_ms > fx_stale_ms {
                return Err(PairQuoteError::FxStale {
                    age_ms,
                    max_ms: fx_stale_ms,
                });
            }
        }
        Ok(usdt_usd_rate)
    } else {
        Ok(1.0)
    }
}

/// Evaluate executable two-leg VWAP prices, impact, freshness, skew, and fees for exact underlying `qty`.
pub fn evaluate_pair_quote(
    ctx: &PairQuoteContext<'_>,
    direction: QuoteDirection,
    underlying_qty: f64,
) -> Result<PairExecutableQuote, PairQuoteError> {
    if !(underlying_qty > 0.0 && underlying_qty.is_finite()) {
        return Err(PairQuoteError::InvalidQty);
    }
    if !ctx.short_contract.linear_comparable
        || !ctx.long_contract.linear_comparable
        || !(ctx.short_contract.multiplier > 0.0 && ctx.long_contract.multiplier > 0.0)
    {
        return Err(PairQuoteError::NonComparableContract);
    }
    if !ctx.short_stream_ok {
        return Err(PairQuoteError::StreamDown {
            venue: ctx.short_spec.venue,
        });
    }
    if !ctx.long_stream_ok {
        return Err(PairQuoteError::StreamDown {
            venue: ctx.long_spec.venue,
        });
    }

    let short_fx = resolve_venue_fx(
        ctx.short_spec.venue,
        ctx.usdt_usd_rate,
        ctx.fx_updated_ts_us,
        ctx.now_us,
        ctx.fx_stale_ms,
    )?;
    let long_fx = resolve_venue_fx(
        ctx.long_spec.venue,
        ctx.usdt_usd_rate,
        ctx.fx_updated_ts_us,
        ctx.now_us,
        ctx.fx_stale_ms,
    )?;

    let short_raw_qty = underlying_qty / ctx.short_contract.multiplier;
    let long_raw_qty = underlying_qty / ctx.long_contract.multiplier;

    let (short_side, long_side) = match direction {
        QuoteDirection::Entry => (Side::Sell, Side::Buy),
        QuoteDirection::Exit => (Side::Buy, Side::Sell),
    };

    let short_sweep = ctx
        .short_book
        .sweep_by_qty(short_side, short_raw_qty, Some(ctx.book_stale_ms), ctx.now_us)
        .map_err(|error| PairQuoteError::ShortBookSweep {
            venue: ctx.short_spec.venue,
            error,
        })?;
    let long_sweep = ctx
        .long_book
        .sweep_by_qty(long_side, long_raw_qty, Some(ctx.book_stale_ms), ctx.now_us)
        .map_err(|error| PairQuoteError::LongBookSweep {
            venue: ctx.long_spec.venue,
            error,
        })?;

    let short_age_ms = ctx.now_us.saturating_sub(short_sweep.book_alive_us) / 1000;
    let long_age_ms = ctx.now_us.saturating_sub(long_sweep.book_alive_us) / 1000;
    let leg_skew_ms = (short_sweep.book_last_update_us - long_sweep.book_last_update_us).abs() / 1000;
    if ctx.max_leg_skew_ms > 0 && leg_skew_ms > ctx.max_leg_skew_ms {
        return Err(PairQuoteError::LegSkewExceeded {
            skew_ms: leg_skew_ms,
            max_skew_ms: ctx.max_leg_skew_ms,
        });
    }

    // Unit USD price per 1 underlying unit
    let short_px_usd = (short_sweep.vwap_px / ctx.short_contract.multiplier) * short_fx;
    let long_px_usd = (long_sweep.vwap_px / ctx.long_contract.multiplier) * long_fx;
    let ref_mid = 0.5 * (short_px_usd + long_px_usd);
    if !(ref_mid > 0.0 && ref_mid.is_finite()) {
        return Err(PairQuoteError::InvalidQty);
    }

    // Both Entry & Exit store `S - L` in `spread_diff_usd_per_unit`:
    // - Entry: `S_entry - L_entry` (higher is better)
    // - Exit:  `X = S_exit - L_exit` (smaller is better, matching §04)
    let spread_diff_usd_per_unit = short_px_usd - long_px_usd;
    let spread_bps = match direction {
        QuoteDirection::Entry => (short_px_usd / long_px_usd - 1.0) * 1e4,
        QuoteDirection::Exit => ((long_px_usd - short_px_usd) / ref_mid) * 1e4,
    };
    let exit_x_bps = ((short_px_usd - long_px_usd) / ref_mid) * 1e4;

    let est_two_leg_fee_usd = underlying_qty * short_px_usd * (ctx.short_fee_bps / 1e4)
        + underlying_qty * long_px_usd * (ctx.long_fee_bps / 1e4);

    Ok(PairExecutableQuote {
        symbol: ctx.symbol.to_uppercase(),
        short_venue: ctx.short_spec.venue,
        long_venue: ctx.long_spec.venue,
        direction,
        underlying_qty,
        short_sweep,
        long_sweep,
        short_px_usd,
        long_px_usd,
        spread_diff_usd_per_unit,
        spread_bps,
        exit_x_bps,
        short_age_ms,
        long_age_ms,
        leg_skew_ms,
        short_fx,
        long_fx,
        short_fee_bps: ctx.short_fee_bps,
        long_fee_bps: ctx.long_fee_bps,
        est_two_leg_fee_usd,
        fee_source: ctx.fee_source,
    })
}

fn gcd_i128(mut a: i128, mut b: i128) -> i128 {
    a = a.abs();
    b = b.abs();
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

fn lcm_i128(a: i128, b: i128) -> i128 {
    if a == 0 || b == 0 {
        return a.max(b);
    }
    let g = gcd_i128(a, b);
    (a / g).saturating_mul(b)
}

/// Exact integer common underlying step size accepted by BOTH venues after contract multiplier scaling.
pub fn common_underlying_step(
    spec_a: &InstrumentSpec,
    mult_a: f64,
    spec_b: &InstrumentSpec,
    mult_b: f64,
) -> Option<f64> {
    if !(mult_a > 0.0 && mult_b > 0.0 && mult_a.is_finite() && mult_b.is_finite()) {
        return None;
    }
    let raw_a = if spec_a.step_size > 0.0 {
        spec_a.step_size
    } else {
        10f64.powi(-(spec_a.size_decimals as i32))
    };
    let raw_b = if spec_b.step_size > 0.0 {
        spec_b.step_size
    } else {
        10f64.powi(-(spec_b.size_decimals as i32))
    };
    let step_a = raw_a * mult_a;
    let step_b = raw_b * mult_b;
    if !(step_a > 0.0 && step_b > 0.0 && step_a.is_finite() && step_b.is_finite()) {
        return None;
    }
    const SCALE: f64 = 1e8;
    let sa = (step_a * SCALE).round() as i128;
    let sb = (step_b * SCALE).round() as i128;
    if sa <= 0 || sb <= 0 {
        return Some(step_a.max(step_b));
    }
    let lcm = lcm_i128(sa, sb);
    let step = lcm as f64 / SCALE;
    if step.is_finite() && step > 0.0 {
        Some(step)
    } else {
        Some(step_a.max(step_b))
    }
}

/// Floor an underlying quantity `raw_qty` onto the exact integer `common_step` grid.
pub fn floor_to_common_step(raw_qty: f64, common_step: f64) -> f64 {
    if !(raw_qty > 0.0 && raw_qty.is_finite() && common_step > 0.0 && common_step.is_finite()) {
        return 0.0;
    }
    const SCALE: f64 = 1e8;
    let step_i = (common_step * SCALE).round() as i128;
    let qty_i = ((raw_qty * SCALE) + 1e-6).floor() as i128;
    if step_i <= 0 || qty_i <= 0 {
        return 0.0;
    }
    let lots = qty_i / step_i;
    (lots * step_i) as f64 / SCALE
}

/// Build deduplicated, floored candidate underlying quantities from percentage tiers
/// (`[100, 50, 25]`) plus optional impact-capped max feasible quantity (§04 KIOXIA sizing).
pub fn build_candidate_qty_grid(
    safe_cap_qty: f64,
    sizes_pct: &[u8],
    impact_cap_qty: Option<f64>,
    common_step: f64,
) -> Vec<(String, f64)> {
    if !(safe_cap_qty > 0.0 && common_step > 0.0) {
        return Vec::new();
    }
    const SCALE: f64 = 1e8;
    let mut raw_cands: Vec<(String, f64)> = Vec::new();
    for &pct in sizes_pct {
        if pct == 0 || pct > 100 {
            continue;
        }
        let target = safe_cap_qty * (pct as f64 / 100.0);
        let q = floor_to_common_step(target, common_step);
        if q > 1e-12 {
            raw_cands.push((format!("{pct}pct"), q));
        }
    }
    if let Some(cap_q) = impact_cap_qty {
        let clamped = cap_q.min(safe_cap_qty);
        let q = floor_to_common_step(clamped, common_step);
        if q > 1e-12 {
            raw_cands.push(("max_impact".to_string(), q));
        }
    }

    // Deduplicate by integer-scaled qty, preserving largest first
    raw_cands.sort_by(|a, b| b.1.total_cmp(&a.1));
    let mut out: Vec<(String, f64)> = Vec::new();
    let mut seen: Vec<i128> = Vec::new();
    for (label, q) in raw_cands {
        let qi = (q * SCALE).round() as i128;
        if qi > 0 && !seen.contains(&qi) {
            seen.push(qi);
            out.push((label, q));
        }
    }
    out
}
