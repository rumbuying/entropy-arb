use crate::basis::{
    compare_with_legacy_close, deterministic_legacy_position_id, evaluate_entry_second_score,
    evaluate_exit_observation, size_bucket_usd, validate_versioned_intent, BasisObserver,
    CandidateSampleTarget, CloseOutcome, EntryDecisionPoint, ExecMode, ExitPositionInput,
    FeeSource, FillQtyInput, FirstLegFillContext, HistoryGroupKey, LedgerFillInput,
    LedgerFundingInput, LegContractSpec, LegFundingSchedule, LiveBasisExitIntent, PairQuoteContext,
    QuoteDirection, SessionBucket,
};
use crate::risk::{effective_initial_margin_rate, RiskManager};
use arb_core::{
    now_ms, now_us, AssetClass, BboSnapshot, CarryCandidateConfig, CarryStrategyConfig, FillEvent,
    InstrumentSpec, OrderBook, OrderStatus, OrderUpdateEvent, Side, UsEquitySession, VenueId,
};
use arb_telemetry::{Telemetry, TradeLogRecord};
use arb_venues::arcus::ARCUS_REST_URL;
use arb_venues::backpack::{
    fetch_backpack_funding_history, fetch_backpack_live_funding, fetch_backpack_market_summaries,
};
use arb_venues::bulk::{bulk_canonical_symbol, fetch_bulk_exchange_info, fetch_bulk_ticker};
use arb_venues::hyperliquid::HL_API_URL;
use arb_venues::lighter::{lighter_canonical_symbol, LIGHTER_MAIN_REST_URL, LIGHTER_RH_REST_URL};
use arb_venues::ondo::{fetch_ondo_funding_rate, fetch_ondo_markets};
use arb_venues::popdex::{
    fetch_popdex_all_tickers, fetch_popdex_funding_history, POPDEX_USER_AGENT,
};
use arb_venues::{ExchangeAdapter, MakerOrderReq, SharedBooks, SharedSpecs, TakerOrderReq};
use chrono::Utc;
use parking_lot::Mutex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info, warn};

const HOURS_PER_YEAR: f64 = 8760.0;
const BINANCE_USDCUSDT_URL: &str = "https://api.binance.com/api/v3/ticker/bookTicker?symbol=USDCUSDT";

fn default_usdt_usd_rate() -> f64 {
    1.0
}

fn default_asset_class_crypto() -> AssetClass {
    AssetClass::Crypto
}

pub fn is_lighter_venue(v: VenueId) -> bool {
    matches!(v, VenueId::LighterMain | VenueId::LighterRh)
}

/// Extra implicit latency-slippage penalty (bps) incurred when using a slow venue as the Taker hedge leg.
/// Measured live Tokyo median hedge latencies: Arcus ~766ms (-6.7bp RT basis), HIP-3 (`hl:io`/`hl:xyz`) ~750ms.
/// Adding this to the venue's Maker savings biases `choose_maker_leg_with_impact` to rest slow venues
/// passively as Maker and send instant Taker hedges to faster venues.
#[inline]
fn slow_hedge_latency_penalty_bps(v: VenueId) -> f64 {
    match v {
        VenueId::Arcus => 2.5,
        VenueId::EntropyIo | VenueId::HlXyz => 2.0,
        _ => 0.0,
    }
}

/// Choose which leg should execute as passive Maker ALO (`Some(true)` = short leg, `Some(false)` = long leg),
/// optimizing for total avoided execution cost = `(taker_fee - maker_fee) + taker_vwap_impact + 0.5 * spread + slow_hedge_penalty`.
/// This ensures thin/slow books (e.g. PopDEX / Arcus / HIP-3) are ALWAYS the passive Maker leg
/// while deep fast books (e.g. Hyperliquid / Lighter / Bulk) absorb the instant Taker hedge!
/// NEVER picks Lighter (`LighterMain` / `LighterRh`) since Lighter adapters are dedicated Taker hedges.
#[allow(clippy::too_many_arguments)]
pub fn choose_maker_leg_with_impact(
    short_venue: VenueId,
    long_venue: VenueId,
    short_maker_fee_bps: f64,
    short_taker_fee_bps: f64,
    long_maker_fee_bps: f64,
    long_taker_fee_bps: f64,
    short_spread_bps: f64,
    long_spread_bps: f64,
    short_taker_impact_bps: f64,
    long_taker_impact_bps: f64,
) -> Option<bool> {
    let s_ok = !is_lighter_venue(short_venue) && short_venue != VenueId::BinanceF;
    let l_ok = !is_lighter_venue(long_venue) && long_venue != VenueId::BinanceF;
    match (s_ok, l_ok) {
        (true, false) => Some(true),
        (false, true) => Some(false),
        (false, false) => None,
        (true, true) => {
            let s_save = (short_taker_fee_bps - short_maker_fee_bps).max(0.0)
                + short_taker_impact_bps.max(0.0)
                + 0.5 * short_spread_bps.max(0.0)
                + slow_hedge_latency_penalty_bps(short_venue);
            let l_save = (long_taker_fee_bps - long_maker_fee_bps).max(0.0)
                + long_taker_impact_bps.max(0.0)
                + 0.5 * long_spread_bps.max(0.0)
                + slow_hedge_latency_penalty_bps(long_venue);
            if (s_save - l_save).abs() > 0.25 {
                Some(s_save > l_save)
            } else {
                Some(short_spread_bps >= long_spread_bps)
            }
        }
    }
}

/// Backward-compatible wrapper assuming 0bp extra multi-level L2 impact.
#[allow(clippy::too_many_arguments)]
pub fn choose_maker_leg(
    short_venue: VenueId,
    long_venue: VenueId,
    short_maker_fee_bps: f64,
    short_taker_fee_bps: f64,
    long_maker_fee_bps: f64,
    long_taker_fee_bps: f64,
    short_spread_bps: f64,
    long_spread_bps: f64,
) -> Option<bool> {
    choose_maker_leg_with_impact(
        short_venue,
        long_venue,
        short_maker_fee_bps,
        short_taker_fee_bps,
        long_maker_fee_bps,
        long_taker_fee_bps,
        short_spread_bps,
        long_spread_bps,
        0.0,
        0.0,
    )
}

/// APR-tiered notional sizing: allocate larger per-leg size to high-conviction high-APR spreads
/// and smaller size to marginal APR spreads while preserving `position_notional_usd` for the mid tier.
pub fn target_notional_for_apr(
    cfg: &CarryStrategyConfig,
    composite_apr_pct: f64,
    hist_apr_pct: f64,
) -> f64 {
    if cfg.high_apr_notional_usd > 0.0
        && composite_apr_pct >= cfg.high_apr_threshold_pct
        && hist_apr_pct >= 30.0
    {
        cfg.high_apr_notional_usd
    } else if cfg.low_apr_notional_usd > 0.0 && composite_apr_pct < cfg.low_apr_threshold_pct {
        cfg.low_apr_notional_usd
    } else {
        cfg.position_notional_usd
    }
}

pub fn target_notional_for_quote(cfg: &CarryStrategyConfig, q: &CarryCandidateQuote) -> f64 {
    if q.target_notional_usd > 0.0 {
        q.target_notional_usd
    } else {
        target_notional_for_apr(cfg, q.composite_apr_pct, q.hist_apr_pct)
    }
}

/// Count `(crypto_slots, equity_slots)` that consume `max_active_positions` / `max_equity_positions`.
/// When `cfg.entry_allowed_venues` is non-empty, legacy draining positions that involve any
/// paused/non-allowed venue are excluded so core venues (`hl-main`, `lighter-main`, `bulk`) are
/// never starved of new-entry slots while old paused-venue positions wind down.
pub fn count_entry_slots(
    cfg: &CarryStrategyConfig,
    equity_symbols: &HashSet<String>,
    positions: &[CarryPosition],
) -> (usize, usize) {
    let mut cr = 0usize;
    let mut eq = 0usize;
    let filter_core = !cfg.entry_allowed_venues.is_empty();
    for p in positions {
        if filter_core
            && (!cfg.entry_allowed_venues.contains(&p.short_venue)
                || !cfg.entry_allowed_venues.contains(&p.long_venue))
        {
            continue;
        }
        if equity_symbols.contains(&p.symbol.to_uppercase()) {
            eq += 1;
        } else {
            cr += 1;
        }
    }
    (cr, eq)
}

/// Passive ALO maker quote price: join best ask (sell) / best bid (buy), stepping 1 effective tick
/// inside on wide spreads (>= 6bp) — including Hyperliquid 5-sigfig markets — without ever crossing the book.
pub fn calc_passive_maker_px(side: Side, bbo: &BboSnapshot, spec: &InstrumentSpec) -> f64 {
    let tick = spec.effective_tick(bbo.mid);
    match side {
        Side::Sell => {
            if tick > 0.0 && bbo.spread_bps >= 6.0 {
                let stepped = spec.round_price(bbo.ask_px - tick, true);
                if stepped > bbo.bid_px + 1e-12 && stepped < bbo.ask_px - 1e-12 {
                    return stepped;
                }
            }
            spec.round_price(bbo.ask_px, true)
        }
        Side::Buy => {
            if tick > 0.0 && bbo.spread_bps >= 6.0 {
                let stepped = spec.round_price(bbo.bid_px + tick, false);
                if stepped < bbo.ask_px - 1e-12 && stepped > bbo.bid_px + 1e-12 {
                    return stepped;
                }
            }
            spec.round_price(bbo.bid_px, false)
        }
    }
}

/// Returns `true` when an unfilled Maker open still enjoys a live dual-Taker windfall basis:
/// crossing basis >= FULL dual-Taker round-trip fees + `buffer_bps`, with tight live spreads on both legs.
#[allow(clippy::too_many_arguments)]
pub fn should_fallback_to_taker_open(
    short_bid_usd: f64,
    long_ask_usd: f64,
    short_taker_fee_bps: f64,
    long_taker_fee_bps: f64,
    short_spread_bps: f64,
    long_spread_bps: f64,
    max_leg_spread_bps: f64,
    buffer_bps: f64,
) -> bool {
    if buffer_bps < 0.0 || short_bid_usd <= 0.0 || long_ask_usd <= 0.0 {
        return false;
    }
    if short_spread_bps > max_leg_spread_bps || long_spread_bps > max_leg_spread_bps {
        return false;
    }
    let taker_basis_bps = (short_bid_usd / long_ask_usd - 1.0) * 1e4;
    let taker_rt_fee_bps = 2.0 * (short_taker_fee_bps + long_taker_fee_bps);
    taker_basis_bps >= taker_rt_fee_bps + buffer_bps
}

fn has_valid_venue_pair(venues: &[VenueId]) -> bool {
    let non_lighter = venues
        .iter()
        .filter(|&&v| !is_lighter_venue(v) && v != VenueId::BinanceF)
        .count();
    let lighter = venues.iter().filter(|&&v| is_lighter_venue(v)).count();
    non_lighter >= 2 || (non_lighter >= 1 && lighter >= 1)
}

/// Pure candidate merger: preserves all explicit config entries (enriching their venue lists from live catalogs),
/// strictly respects `excluded` (protecting `perp-vol-rs` & active Mode B), and appends top liquid cross-venue
/// Crypto & US-Equity overlaps up to `max_crypto` / `max_equity`.
pub fn merge_discovered_candidates(
    existing: &[CarryCandidateConfig],
    discovered_crypto: Vec<(String, Vec<VenueId>, f64)>,
    discovered_equity: Vec<(String, Vec<VenueId>, f64)>,
    excluded: &HashSet<String>,
    max_crypto: usize,
    max_equity: usize,
) -> Vec<CarryCandidateConfig> {
    merge_discovered_candidates_scoped(
        existing,
        discovered_crypto,
        discovered_equity,
        excluded,
        &HashMap::new(),
        max_crypto,
        max_equity,
    )
}

/// Pure candidate merger with per-venue symbol exclusions (isolates shared vol venues without
/// blocking dedicated Carry pools like `Bulk-Arb <-> HL-Arb`).
pub fn merge_discovered_candidates_scoped(
    existing: &[CarryCandidateConfig],
    mut discovered_crypto: Vec<(String, Vec<VenueId>, f64)>,
    mut discovered_equity: Vec<(String, Vec<VenueId>, f64)>,
    excluded: &HashSet<String>,
    excluded_venues: &HashMap<VenueId, HashSet<String>>,
    max_crypto: usize,
    max_equity: usize,
) -> Vec<CarryCandidateConfig> {
    let venue_ok = |v: VenueId, sym_upper: &str| -> bool {
        !excluded_venues
            .get(&v)
            .map(|set| set.contains(sym_upper))
            .unwrap_or(false)
    };
    let mut disc_venues: HashMap<String, Vec<VenueId>> = HashMap::new();
    for (s, vs, _) in discovered_crypto.iter().chain(discovered_equity.iter()) {
        let su = s.to_uppercase();
        let filtered: Vec<VenueId> = vs.iter().copied().filter(|&v| venue_ok(v, &su)).collect();
        disc_venues.insert(su, filtered);
    }

    let mut out: Vec<CarryCandidateConfig> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut crypto_cnt = 0usize;
    let mut equity_cnt = 0usize;

    for orig in existing {
        let su = orig.symbol.to_uppercase();
        if excluded.contains(&su) || !seen.insert(su.clone()) {
            continue;
        }
        let mut c = orig.clone();
        c.symbol = su.clone();
        c.venues.retain(|&v| venue_ok(v, &su));
        if let Some(extra_vs) = disc_venues.get(&su) {
            for &v in extra_vs {
                if venue_ok(v, &su) && !c.venues.contains(&v) {
                    c.venues.push(v);
                }
            }
        }
        if !has_valid_venue_pair(&c.venues) {
            continue;
        }
        match c.asset_class {
            AssetClass::Crypto => crypto_cnt += 1,
            AssetClass::UsEquity => equity_cnt += 1,
        }
        out.push(c);
    }

    let sort_by_richness = |a: &(String, Vec<VenueId>, f64), b: &(String, Vec<VenueId>, f64)| {
        b.1.len()
            .cmp(&a.1.len())
            .then_with(|| b.2.partial_cmp(&a.2).unwrap_or(std::cmp::Ordering::Equal))
            .then_with(|| a.0.cmp(&b.0))
    };
    discovered_crypto.sort_by(sort_by_richness);
    discovered_equity.sort_by(sort_by_richness);

    for (sym, venues, _) in discovered_crypto {
        if crypto_cnt >= max_crypto {
            break;
        }
        let su = sym.to_uppercase();
        let filtered: Vec<VenueId> = venues.into_iter().filter(|&v| venue_ok(v, &su)).collect();
        if excluded.contains(&su) || !has_valid_venue_pair(&filtered) || !seen.insert(su.clone()) {
            continue;
        }
        out.push(CarryCandidateConfig {
            symbol: su,
            venues: filtered,
            asset_class: AssetClass::Crypto,
            lighter_symbol: None,
            lighter_main_symbol: None,
            arcus_symbol: None,
            entropy_symbol: None,
            popdex_symbol: None,
            bulk_symbol: None,
            backpack_symbol: None,
            ondo_symbol: None,
            xyz_symbol: None,
        });
        crypto_cnt += 1;
    }

    for (sym, venues, _) in discovered_equity {
        if equity_cnt >= max_equity {
            break;
        }
        let su = sym.to_uppercase();
        let filtered: Vec<VenueId> = venues.into_iter().filter(|&v| venue_ok(v, &su)).collect();
        if excluded.contains(&su) || !has_valid_venue_pair(&filtered) || !seen.insert(su.clone()) {
            continue;
        }
        out.push(CarryCandidateConfig {
            symbol: su,
            venues: filtered,
            asset_class: AssetClass::UsEquity,
            lighter_symbol: None,
            lighter_main_symbol: None,
            arcus_symbol: None,
            entropy_symbol: None,
            popdex_symbol: None,
            bulk_symbol: None,
            backpack_symbol: None,
            ondo_symbol: None,
            xyz_symbol: None,
        });
        equity_cnt += 1;
    }

    out
}

/// Load persisted active Carry positions from `{log_dir}/carry_state.json` (used at boot
/// to pin open positions into the candidate list before discovery caps or volume filters run).
pub fn load_persisted_active_positions(log_dir: &str) -> Vec<CarryPosition> {
    let path = format!("{}/carry_state.json", log_dir);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<CarryStateFile>(&raw).ok())
        .map(|st| st.active_positions)
        .unwrap_or_default()
}

/// Pin every persisted active Carry position's `(symbol, short_venue, long_venue)` into `candidates`
/// so an open on-chain position can NEVER be dropped on restart by discovery caps or temporary volume dips.
pub fn pin_active_positions_into_candidates(
    candidates: &mut Vec<CarryCandidateConfig>,
    active_positions: &[CarryPosition],
) -> usize {
    let mut pinned = 0usize;
    for pos in active_positions {
        if pos.short_venue == pos.long_venue || pos.symbol.trim().is_empty() {
            continue;
        }
        let su = pos.symbol.trim().to_uppercase();
        if let Some(existing) = candidates
            .iter_mut()
            .find(|c| c.symbol.eq_ignore_ascii_case(&su))
        {
            let mut added_leg = false;
            for v in [pos.short_venue, pos.long_venue] {
                if !existing.venues.contains(&v) {
                    existing.venues.push(v);
                    added_leg = true;
                }
            }
            if added_leg {
                pinned += 1;
            }
        } else {
            let is_24h_rwa = matches!(
                su.as_str(),
                "KIOXIA" | "SKHYNIX" | "SKHX" | "SPCX" | "DRAM" | "UNITREE" | "CXMT" | "ZHIPU" | "MINIMAX" | "ANT"
            );
            let asset_class = if !is_24h_rwa
                && (matches!(pos.short_venue, VenueId::EntropyIo | VenueId::HlXyz)
                    || matches!(pos.long_venue, VenueId::EntropyIo | VenueId::HlXyz))
            {
                AssetClass::UsEquity
            } else {
                AssetClass::Crypto
            };
            candidates.push(CarryCandidateConfig {
                symbol: su,
                venues: vec![pos.short_venue, pos.long_venue],
                asset_class,
                lighter_symbol: None,
                lighter_main_symbol: None,
                arcus_symbol: None,
                entropy_symbol: None,
                popdex_symbol: None,
                bulk_symbol: None,
                backpack_symbol: None,
                ondo_symbol: None,
                xyz_symbol: None,
            });
            pinned += 1;
        }
    }
    pinned
}

/// Safe on-chain flat-prune gate: NEVER prunes a persisted Carry position unless BOTH venues loaded
/// its spec, BOTH venues completed a fresh REST account reconcile AFTER engine boot AND AFTER the
/// last trade, at least 30s elapsed since boot & 45s since last trade, AND both legs are genuinely flat.
#[allow(clippy::too_many_arguments)]
pub fn should_prune_flat_carry_position(
    now_us_val: i64,
    boot_ts_us: i64,
    pos_opened_ts_us: i64,
    pos_last_trade_ts_us: i64,
    has_short_spec: bool,
    has_long_spec: bool,
    short_last_sync_us: i64,
    long_last_sync_us: i64,
    short_pos: f64,
    long_pos: f64,
    min_base: f64,
) -> bool {
    if !has_short_spec || !has_long_spec {
        return false;
    }
    let last_trade = pos_last_trade_ts_us.max(pos_opened_ts_us);
    if now_us_val - boot_ts_us < 30_000_000 || now_us_val - last_trade < 45_000_000 {
        return false;
    }
    let min_sync_ts = boot_ts_us.max(last_trade + 5_000_000);
    if short_last_sync_us <= min_sync_ts || long_last_sync_us <= min_sync_ts {
        return false;
    }
    let thresh = min_base.max(1e-6) * 0.5;
    short_pos.abs() < thresh && long_pos.abs() < thresh
}

/// Detect an unmanaged delta-neutral short+long hedged pair present on-chain across two distinct
/// valid Carry venues (`|short - long| / max <= 5%`, notional >= $20/leg) so orphaned positions
/// are automatically re-adopted under 15s liquidation and funding-flip monitoring.
pub fn detect_orphaned_hedged_pair(
    venue_positions: &[(VenueId, f64)],
    ref_px: f64,
) -> Option<(VenueId, VenueId, f64)> {
    if !ref_px.is_finite() || ref_px <= 0.0 {
        return None;
    }
    let mut best_short: Option<(VenueId, f64)> = None;
    let mut best_long: Option<(VenueId, f64)> = None;
    for &(v, qty) in venue_positions {
        if qty < -1e-12 {
            let sz = -qty;
            if best_short.map(|(_, s)| sz > s).unwrap_or(true) {
                best_short = Some((v, sz));
            }
        } else if qty > 1e-12 {
            if best_long.map(|(_, l)| qty > l).unwrap_or(true) {
                best_long = Some((v, qty));
            }
        }
    }
    let ((sv, s_open), (lv, l_open)) = (best_short?, best_long?);
    if sv == lv || (is_lighter_venue(sv) && is_lighter_venue(lv)) {
        return None;
    }
    let matched = s_open.min(l_open);
    let max_leg = s_open.max(l_open);
    if max_leg <= 1e-12 || (s_open - l_open).abs() / max_leg > 0.05 {
        return None;
    }
    if matched * ref_px < 20.0 {
        return None;
    }
    Some((sv, lv, matched))
}

/// Detect an unmanaged single-leg naked position present on-chain on strictly ONE valid Carry
/// venue (`|qty| * ref_px >= min_usd`, and NO other venue holds a non-dust position `>= $5` on the
/// same symbol). Used as a last-line safety net against cancel-race / crash-induced naked legs
/// without ever colliding with hedged pairs (handled by `detect_orphaned_hedged_pair`).
pub fn detect_untracked_naked_single_leg(
    venue_positions: &[(VenueId, f64)],
    ref_px: f64,
    min_usd: f64,
) -> Option<(VenueId, f64)> {
    if !ref_px.is_finite() || ref_px <= 0.0 || !min_usd.is_finite() || min_usd <= 0.0 {
        return None;
    }
    let mut non_dust: Vec<(VenueId, f64)> = venue_positions
        .iter()
        .copied()
        .filter(|&(_, q)| q.is_finite() && q.abs() * ref_px >= 5.0)
        .collect();
    if non_dust.len() != 1 {
        return None;
    }
    let (v, q) = non_dust.pop()?;
    if q.abs() * ref_px >= min_usd {
        Some((v, q))
    } else {
        None
    }
}

/// Pure fallback detector for a cancel-race Maker fill that slipped past `active_maker` draining
/// (e.g., Hyperliquid WS `userFills` arriving after cancel ACK or with an unmatched order ID).
/// Strictly requires `last_fill_ts_us >= attempt_start_us` so 15s REST reconciles NEVER trigger false
/// recoveries — ONLY a real live WS `[FILL]` recorded by `RiskManager::apply_fill` during this attempt.
pub fn detect_missed_maker_fill_from_risk_delta(
    pos_before: f64,
    pos_now: f64,
    last_fill_ts_us: i64,
    attempt_start_us: i64,
    side1: Side,
    target_qty: f64,
    min_base: f64,
) -> Option<f64> {
    if last_fill_ts_us < attempt_start_us
        || !pos_before.is_finite()
        || !pos_now.is_finite()
        || !target_qty.is_finite()
        || target_qty <= 0.0
    {
        return None;
    }
    let delta_in_side = (pos_now - pos_before) * side1.sign();
    let floor = min_base.max(1e-9);
    if delta_in_side >= floor && delta_in_side <= target_qty * 1.05 {
        Some(delta_in_side.min(target_qty))
    } else {
        None
    }
}

/// Returns `true` for commodities, stock indices, or FX pairs so auto-discovery stays focused
/// strictly on Crypto and Equities/Pre-IPO (even on venues like Lighter/PopDEX/Bulk that lack category tags).
pub fn is_commodity_index_or_fx(sym: &str, arc_cat: Option<&str>) -> bool {
    if matches!(arc_cat, Some("COMMODITIES") | Some("INDICES") | Some("FOREX")) {
        return true;
    }
    matches!(
        sym.trim().to_uppercase().as_str(),
        "WTI"
            | "BRENT"
            | "BRENTOIL"
            | "NATGAS"
            | "XYZ100"
            | "SP500"
            | "JP225"
            | "KR200"
            | "NIFTY"
            | "VIX"
            | "TTF"
            | "URANIUM"
            | "ALUMINIUM"
            | "WHEAT"
            | "PLATINUM"
            | "PALLADIUM"
            | "US500"
            | "US100"
            | "US30"
            | "NAS100"
            | "SPX500"
            | "DJI"
            | "NDX"
            | "DXY"
            | "XAG"
            | "XAU"
            | "XPT"
            | "XPD"
            | "GOLD"
            | "SILVER"
            | "OIL"
            | "CL"
            | "NG"
            | "NGAS"
            | "HG"
            | "COPPER"
            | "SLV"
            | "USO"
            | "GLD"
            | "UNG"
            | "EURUSD"
            | "GBPUSD"
            | "USDJPY"
            | "AUDUSD"
            | "USDCHF"
            | "USDCAD"
            | "NZDUSD"
            | "USDKRW"
            | "EURGBP"
            | "EURJPY"
            | "GBPJPY"
            | "CHF"
            | "JPY"
            | "EUR"
            | "GBP"
            | "AUD"
            | "CAD"
            | "KRW"
    )
}

/// Cross-venue mark-price sanity guard: drops zero/inactive books and incompatible contract scales
/// (e.g. KRW-quoted `SKHYNIX` at 1.23M on Lighter vs USD-quoted `$883` on PopDEX/Bulk, or `$2407`
/// legacy `SPACEX` vs `$153.5` `SPCX`) by selecting the largest cluster of venues within 10% of each other.
pub fn filter_price_compatible_venues(venue_prices: &[(VenueId, f64)]) -> Vec<VenueId> {
    let valid: Vec<(VenueId, f64)> = venue_prices
        .iter()
        .copied()
        .filter(|&(_, px)| px.is_finite() && px > 0.0)
        .collect();
    if valid.len() < 2 {
        return Vec::new();
    }
    let anchor_priority = |v: VenueId| -> usize {
        match v {
            VenueId::HlMain | VenueId::EntropyIo | VenueId::HlXyz => 4,
            VenueId::Arcus | VenueId::Bulk | VenueId::Backpack | VenueId::Ondo => 3,
            VenueId::PopDex => 2,
            VenueId::LighterMain | VenueId::LighterRh => 1,
            VenueId::BinanceF => 0,
        }
    };
    let mut best_cluster: Vec<VenueId> = Vec::new();
    let mut best_prio: usize = 0;
    for &(_, ref_px) in &valid {
        let mut cluster: Vec<VenueId> = Vec::new();
        let mut prio = 0usize;
        for &(v, px) in &valid {
            let ratio = px.max(ref_px) / px.min(ref_px);
            if ratio <= 1.10 {
                cluster.push(v);
                prio += anchor_priority(v);
            }
        }
        if cluster.len() > best_cluster.len()
            || (cluster.len() == best_cluster.len() && prio > best_prio)
        {
            best_cluster = cluster;
            best_prio = prio;
        }
    }
    if best_cluster.len() < 2 {
        Vec::new()
    } else {
        best_cluster
    }
}

/// Boot-time multi-venue market auto-discovery across HL Main, EntropyIo, Lighter-Main, Lighter-RH,
/// Arcus, PopDEX, Bulk, Backpack, and Ondo (strictly skipping `excluded`, per-venue `excluded_venues`,
/// commodities/indices/FX, and cross-venue mark-price scale mismatches).
#[allow(clippy::too_many_arguments)]
pub async fn discover_carry_candidates(
    cfg: &CarryStrategyConfig,
    excluded: &HashSet<String>,
    excluded_venues: &HashMap<VenueId, HashSet<String>>,
    popdex_enabled: bool,
    lighter_main_enabled: bool,
    bulk_enabled: bool,
    backpack_enabled: bool,
    ondo_enabled: bool,
) -> Vec<CarryCandidateConfig> {
    let http = match Client::builder()
        .timeout(Duration::from_secs(12))
        .user_agent(POPDEX_USER_AGENT)
        .build()
    {
        Ok(c) => c,
        Err(_) => return cfg.candidates.clone(),
    };

    let f_hl = async {
        http.post(format!("{HL_API_URL}/info"))
            .json(&json!({"type": "metaAndAssetCtxs"}))
            .send()
            .await
            .ok()?
            .json::<Value>()
            .await
            .ok()
    };
    let f_io = async {
        http.post(format!("{HL_API_URL}/info"))
            .json(&json!({"type": "metaAndAssetCtxs", "dex": "io"}))
            .send()
            .await
            .ok()?
            .json::<Value>()
            .await
            .ok()
    };
    let f_xyz = async {
        http.post(format!("{HL_API_URL}/info"))
            .json(&json!({"type": "metaAndAssetCtxs", "dex": "xyz"}))
            .send()
            .await
            .ok()?
            .json::<Value>()
            .await
            .ok()
    };
    let f_lm = async {
        if !lighter_main_enabled {
            return None;
        }
        http.get(format!("{LIGHTER_MAIN_REST_URL}/api/v1/orderBookDetails"))
            .send()
            .await
            .ok()?
            .json::<Value>()
            .await
            .ok()
    };
    let f_lrh = async {
        http.get(format!("{LIGHTER_RH_REST_URL}/api/v1/orderBookDetails"))
            .send()
            .await
            .ok()?
            .json::<Value>()
            .await
            .ok()
    };
    let f_arc = async {
        http.get(format!("{ARCUS_REST_URL}/v1/markets"))
            .send()
            .await
            .ok()?
            .json::<Value>()
            .await
            .ok()
    };
    let f_pd = async {
        if !popdex_enabled {
            return None;
        }
        fetch_popdex_all_tickers(&http).await.ok()
    };
    let f_blk = async {
        if !bulk_enabled {
            return None;
        }
        fetch_bulk_exchange_info(&http).await.ok()
    };
    let f_bp = async {
        if !backpack_enabled {
            return None;
        }
        fetch_backpack_market_summaries(&http).await.ok()
    };
    let f_ondo = async {
        if !ondo_enabled {
            return None;
        }
        fetch_ondo_markets(&http).await.ok()
    };

    let (r_hl, r_io, r_xyz, r_lm, r_lrh, r_arc, r_pd, r_blk, r_bp, r_ondo) =
        tokio::join!(f_hl, f_io, f_xyz, f_lm, f_lrh, f_arc, f_pd, f_blk, f_bp, f_ondo);

    let clean_sym = |raw: &str| -> Option<String> {
        let s = raw.trim().to_uppercase();
        if s.is_empty()
            || s.len() > 16
            || s.contains('/')
            || s.contains('-')
            || s.contains(':')
            || s.contains(' ')
        {
            None
        } else {
            Some(s)
        }
    };
    let parse_num = |v: Option<&Value>| -> f64 {
        v.and_then(|x| {
            x.as_f64()
                .or_else(|| x.as_str().and_then(|s| s.parse::<f64>().ok()))
        })
        .unwrap_or(0.0)
    };

    // HL Main: symbol -> (vol_24h, mark_px)
    let mut hl_map: HashMap<String, (f64, f64)> = HashMap::new();
    if let Some(arr) = r_hl.as_ref().and_then(|v| v.as_array()) {
        if arr.len() >= 2 {
            if let (Some(uni), Some(ctxs)) = (
                arr[0].get("universe").and_then(|u| u.as_array()),
                arr[1].as_array(),
            ) {
                for (a, c) in uni.iter().zip(ctxs.iter()) {
                    if a.get("isDelisted").and_then(|x| x.as_bool()).unwrap_or(false) {
                        continue;
                    }
                    if let Some(sym) = a.get("name").and_then(|x| x.as_str()).and_then(clean_sym) {
                        let vol = parse_num(c.get("dayNtlVlm"));
                        let px = parse_num(c.get("markPx").or_else(|| c.get("midPx")));
                        hl_map.insert(sym, (vol, px));
                    }
                }
            }
        }
    }

    // Entropy hl:io: symbol -> (vol_24h, mark_px)
    let mut io_map: HashMap<String, (f64, f64)> = HashMap::new();
    if let Some(arr) = r_io.as_ref().and_then(|v| v.as_array()) {
        if arr.len() >= 2 {
            if let (Some(uni), Some(ctxs)) = (
                arr[0].get("universe").and_then(|u| u.as_array()),
                arr[1].as_array(),
            ) {
                for (a, c) in uni.iter().zip(ctxs.iter()) {
                    if a.get("isDelisted").and_then(|x| x.as_bool()).unwrap_or(false) {
                        continue;
                    }
                    let raw = a.get("name").and_then(|x| x.as_str()).unwrap_or("");
                    let tail = raw.split(':').last().unwrap_or(raw);
                    if let Some(sym) = clean_sym(tail) {
                        let vol = parse_num(c.get("dayNtlVlm"));
                        let px = parse_num(c.get("markPx").or_else(|| c.get("midPx")));
                        io_map.insert(sym, (vol, px));
                    }
                }
            }
        }
    }

    // Trade.xyz hl:xyz: symbol -> (vol_24h, mark_px)
    let mut xyz_map: HashMap<String, (f64, f64)> = HashMap::new();
    if let Some(arr) = r_xyz.as_ref().and_then(|v| v.as_array()) {
        if arr.len() >= 2 {
            if let (Some(uni), Some(ctxs)) = (
                arr[0].get("universe").and_then(|u| u.as_array()),
                arr[1].as_array(),
            ) {
                for (a, c) in uni.iter().zip(ctxs.iter()) {
                    if a.get("isDelisted").and_then(|x| x.as_bool()).unwrap_or(false) {
                        continue;
                    }
                    let raw = a.get("name").and_then(|x| x.as_str()).unwrap_or("");
                    let tail = raw.split(':').last().unwrap_or(raw);
                    if let Some(sym) = clean_sym(tail) {
                        let vol = parse_num(c.get("dayNtlVlm"));
                        let px = parse_num(c.get("markPx").or_else(|| c.get("midPx")));
                        xyz_map.insert(sym, (vol, px));
                    }
                }
            }
        }
    }

    // Lighter Main & RH: canonical symbol -> (vol_24h, last_trade_px, is_crypto_pool)
    // Normalizes 1000PEPE -> KPEPE, 1000BONK -> KBONK, 1000SHIB -> KSHIB, 1000FLOKI -> KFLOKI!
    let parse_lighter = |resp: &Option<Value>| -> HashMap<String, (f64, f64, bool)> {
        let mut map = HashMap::new();
        let obs = resp
            .as_ref()
            .and_then(|v| {
                v.get("order_book_details")
                    .or_else(|| v.get("order_books"))
                    .and_then(|x| x.as_array())
            });
        if let Some(obs) = obs {
            for ob in obs {
                let active = ob.get("status").and_then(|s| s.as_str()) == Some("active");
                let is_perp = ob
                    .get("market_type")
                    .and_then(|s| s.as_str())
                    .unwrap_or("perp")
                    == "perp";
                let mid = ob.get("market_id").and_then(|x| x.as_i64()).unwrap_or(-1);
                if active && is_perp && mid >= 0 && mid != 255 {
                    if let Some(raw_sym) = ob.get("symbol").and_then(|x| x.as_str()).and_then(clean_sym) {
                        let sym = lighter_canonical_symbol(&raw_sym);
                        let vol = parse_num(ob.get("daily_quote_token_volume"));
                        let px = parse_num(ob.get("last_trade_price"));
                        let ins_idx = ob
                            .get("market_config")
                            .and_then(|mc| mc.get("insurance_fund_account_index"))
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        // Lighter crypto pool uses 281474976710655; RWA/equities/commodities use ...654
                        let is_crypto_pool = ins_idx == 281474976710655;
                        map.insert(sym, (vol, px, is_crypto_pool));
                    }
                }
            }
        }
        map
    };
    let lm_map = parse_lighter(&r_lm);
    let lrh_map = parse_lighter(&r_lrh);

    // Arcus: symbol -> (category, vol_24h, mark_px)
    let mut arc_map: HashMap<String, (String, f64, f64)> = HashMap::new();
    if let Some(val) = r_arc.as_ref() {
        let list = val
            .as_array()
            .or_else(|| val.get("markets").and_then(|x| x.as_array()))
            .or_else(|| val.get("data").and_then(|x| x.as_array()));
        if let Some(arr) = list {
            for m in arr {
                let st = m.get("status").and_then(|x| x.as_str()).unwrap_or("");
                if !st.eq_ignore_ascii_case("ONLINE") {
                    continue;
                }
                let cat = m
                    .get("category")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_uppercase();
                let vol = parse_num(m.get("volume24hNotional"));
                let px = parse_num(
                    m.get("markPrice")
                        .or_else(|| m.get("lastPrice"))
                        .or_else(|| m.get("indexPrice")),
                );
                if let Some(sym) = m.get("baseAsset").and_then(|x| x.as_str()).and_then(clean_sym) {
                    arc_map.insert(sym, (cat, vol, px));
                }
            }
        }
    }

    // PopDEX: symbol -> (turnover_24h, mark_px)
    let mut pd_map: HashMap<String, (f64, f64)> = HashMap::new();
    if let Some(tickers) = r_pd {
        for t in tickers {
            let trimmed = t
                .symbol
                .trim_end_matches("USDT")
                .trim_end_matches("USDC");
            if let Some(sym) = clean_sym(trimmed) {
                let px = if t.mark_price > 0.0 {
                    t.mark_price
                } else if t.bid1 > 0.0 && t.ask1 > 0.0 {
                    0.5 * (t.bid1 + t.ask1)
                } else {
                    0.0
                };
                pd_map.insert(sym, (t.turnover_24h, px));
            }
        }
    }

    // Bulk: fetch live tickers in parallel for all TRADING markets (~29 total) so we have
    // real mark prices + 24h volumes for scale sanity checking and non-HL pair discovery!
    let mut bulk_map: HashMap<String, (f64, f64)> = HashMap::new();
    if let Some(rows) = r_blk {
        let natives: Vec<(String, String)> = rows
            .iter()
            .filter(|r| r.get("status").and_then(|v| v.as_str()) == Some("TRADING"))
            .filter_map(|r| {
                let native = r.get("symbol").and_then(|v| v.as_str())?;
                let canon = bulk_canonical_symbol(native);
                clean_sym(&canon).map(|sym| (sym, native.to_string()))
            })
            .collect();
        let futs: Vec<_> = natives
            .iter()
            .map(|(sym, native)| {
                let http_ref = &http;
                async move { (sym.clone(), fetch_bulk_ticker(http_ref, native).await) }
            })
            .collect();
        for (sym, ticker_opt) in futures_util::future::join_all(futs).await {
            if let Some(t) = ticker_opt {
                bulk_map.insert(sym, (t.quote_volume_24h, t.mark_price));
            }
        }
    }

    // Backpack: canonical symbol -> (quote_vol_24h, mark_px, is_us_equity)
    let mut bp_map: HashMap<String, (f64, f64, bool)> = HashMap::new();
    if let Some(rows) = r_bp {
        for r in rows {
            if let Some(sym) = clean_sym(&r.canonical_symbol) {
                bp_map.insert(sym, (r.quote_volume_24h, r.mark_price, r.is_us_equity));
            }
        }
    }

    let mut all_syms: HashSet<String> = HashSet::new();
    all_syms.extend(hl_map.keys().cloned());
    all_syms.extend(io_map.keys().cloned());
    all_syms.extend(xyz_map.keys().cloned());
    all_syms.extend(lm_map.keys().cloned());
    all_syms.extend(lrh_map.keys().cloned());
    all_syms.extend(arc_map.keys().cloned());
    all_syms.extend(pd_map.keys().cloned());
    all_syms.extend(bulk_map.keys().cloned());
    all_syms.extend(bp_map.keys().cloned());

    // Ondo: fetch live mark prices ONLY for Ondo markets overlapping at least one other venue
    // (polite batched REST calls to `/v1/perps/funding_rates?market=...` for scale sanity checking).
    let mut ondo_map: HashMap<String, f64> = HashMap::new();
    if let Some(mkts) = r_ondo {
        let overlap_ondo: Vec<(String, String)> = mkts
            .into_iter()
            .filter_map(|m| {
                let sym = clean_sym(&m.canonical_symbol)?;
                if all_syms.contains(&sym) && !excluded.contains(&sym) {
                    Some((sym, m.native_market))
                } else {
                    None
                }
            })
            .collect();
        for chunk in overlap_ondo.chunks(12) {
            let futs: Vec<_> = chunk
                .iter()
                .map(|(sym, native)| {
                    let http_ref = &http;
                    async move { (sym.clone(), fetch_ondo_funding_rate(http_ref, native).await) }
                })
                .collect();
            for (sym, sample_opt) in futures_util::future::join_all(futs).await {
                if let Some(s) = sample_opt {
                    if s.mark_price > 0.0 && s.mark_price.is_finite() {
                        ondo_map.insert(sym, s.mark_price);
                    }
                }
            }
        }
    }
    all_syms.extend(ondo_map.keys().cloned());

    let min_vol = cfg.auto_discover_min_24h_vol_usd.max(0.0);
    let mut disc_crypto: Vec<(String, Vec<VenueId>, f64)> = Vec::new();
    let mut disc_equity: Vec<(String, Vec<VenueId>, f64)> = Vec::new();

    for sym in all_syms {
        if excluded.contains(&sym) {
            continue;
        }
        let arc_cat = arc_map.get(&sym).map(|(c, _, _)| c.as_str());
        // Strictly skip commodities, stock indices, and FX pairs
        if is_commodity_index_or_fx(&sym, arc_cat) {
            continue;
        }

        // 24/7 Pre-IPO & Asian memory/AI perps trade around the clock without US Regular session gating
        let is_24h_rwa = matches!(
            sym.as_str(),
            "KIOXIA" | "SKHYNIX" | "SKHX" | "SPCX" | "DRAM" | "UNITREE" | "CXMT" | "ZHIPU" | "MINIMAX" | "ANT"
        );
        let lm_is_crypto = lm_map.get(&sym).map(|x| x.2).unwrap_or(false);
        let lrh_is_crypto = lrh_map.get(&sym).map(|x| x.2).unwrap_or(false);
        let bp_is_crypto = bp_map.get(&sym).map(|x| !x.2).unwrap_or(false);
        let is_crypto = is_24h_rwa
            || hl_map.contains_key(&sym)
            || arc_cat == Some("CRYPTO")
            || ((lm_is_crypto || lrh_is_crypto || bp_is_crypto)
                && !io_map.contains_key(&sym)
                && !xyz_map.contains_key(&sym)
                && arc_cat != Some("EQUITIES"));
        let is_equity = !is_crypto;

        let mut venue_prices: Vec<(VenueId, f64)> = Vec::new();
        if is_crypto {
            if let Some(&(_, px)) = hl_map.get(&sym) {
                venue_prices.push((VenueId::HlMain, px));
            }
        }
        if is_equity || is_24h_rwa {
            if let Some(&(_, px)) = io_map.get(&sym) {
                venue_prices.push((VenueId::EntropyIo, px));
            }
            if let Some(&(_, px)) = xyz_map.get(&sym) {
                venue_prices.push((VenueId::HlXyz, px));
            }
        }
        if let Some(&(_, px, _)) = lm_map.get(&sym) {
            venue_prices.push((VenueId::LighterMain, px));
        }
        if let Some(&(_, px, _)) = lrh_map.get(&sym) {
            venue_prices.push((VenueId::LighterRh, px));
        }
        if let Some(&(_, _, px)) = arc_map.get(&sym) {
            venue_prices.push((VenueId::Arcus, px));
        }
        if let Some(&(_, px)) = pd_map.get(&sym) {
            venue_prices.push((VenueId::PopDex, px));
        }
        if let Some(&(_, px)) = bulk_map.get(&sym) {
            venue_prices.push((VenueId::Bulk, px));
        }
        if let Some(&(_, px, _)) = bp_map.get(&sym) {
            venue_prices.push((VenueId::Backpack, px));
        }
        if let Some(&px) = ondo_map.get(&sym) {
            venue_prices.push((VenueId::Ondo, px));
        }

        venue_prices.retain(|(v, _)| {
            !excluded_venues
                .get(v)
                .map(|set| set.contains(&sym))
                .unwrap_or(false)
        });

        let venues = filter_price_compatible_venues(&venue_prices);
        if !has_valid_venue_pair(&venues) {
            continue;
        }

        // Compute best 24h volume across surviving price-compatible venues
        let mut vol_score = 0.0f64;
        for &v in &venues {
            let vv = match v {
                VenueId::HlMain => hl_map.get(&sym).map(|x| x.0).unwrap_or(0.0),
                VenueId::EntropyIo => io_map.get(&sym).map(|x| x.0).unwrap_or(0.0),
                VenueId::HlXyz => xyz_map.get(&sym).map(|x| x.0).unwrap_or(0.0),
                VenueId::LighterMain => lm_map.get(&sym).map(|x| x.0).unwrap_or(0.0),
                VenueId::LighterRh => lrh_map.get(&sym).map(|x| x.0).unwrap_or(0.0),
                VenueId::Arcus => arc_map.get(&sym).map(|x| x.1).unwrap_or(0.0),
                VenueId::PopDex => pd_map.get(&sym).map(|x| x.0).unwrap_or(0.0),
                VenueId::Bulk => bulk_map.get(&sym).map(|x| x.0).unwrap_or(0.0),
                VenueId::Backpack => bp_map.get(&sym).map(|x| x.0).unwrap_or(0.0),
                VenueId::Ondo | VenueId::BinanceF => 0.0,
            };
            vol_score = vol_score.max(vv);
        }
        if vol_score < min_vol {
            continue;
        }

        if is_crypto {
            disc_crypto.push((sym, venues, vol_score));
        } else {
            disc_equity.push((sym, venues, vol_score));
        }
    }

    let merged = merge_discovered_candidates_scoped(
        &cfg.candidates,
        disc_crypto,
        disc_equity,
        excluded,
        excluded_venues,
        cfg.auto_discover_max_crypto,
        cfg.auto_discover_max_equity,
    );
    let n_cr = merged
        .iter()
        .filter(|c| c.asset_class == AssetClass::Crypto)
        .count();
    let n_eq = merged
        .iter()
        .filter(|c| c.asset_class == AssetClass::UsEquity)
        .count();
    info!(
        "[CARRY-DISCOVER] merged {} candidates ({} crypto, {} us-equity) from live venues (excluded {} ignored/mode-b)",
        merged.len(),
        n_cr,
        n_eq,
        excluded.len()
    );
    merged
}

/// Convert a venue-quoted price to common USD/USDC units.
/// PopDEX settles and quotes in USDT, whereas HL/Arcus/Lighter settle in USDC/USD.
/// Without this conversion, a -12bp USDT discount makes `SHORT PopDEX / LONG USDC`
/// appear artificially +12bp richer than true USD fair value.
pub fn venue_price_to_usd(venue: VenueId, raw_px: f64, usdt_usd_rate: f64) -> f64 {
    if venue == VenueId::PopDex && usdt_usd_rate.is_finite() && (0.90..=1.10).contains(&usdt_usd_rate)
    {
        raw_px * usdt_usd_rate
    } else {
        raw_px
    }
}
const HIST_CACHE_TTL_US: i64 = 15 * 60 * 1_000_000; // 15 min historical funding cache
const STALE_LIVE_MIN_HOURS: f64 = 24.0;
const STALE_LIVE_MAX_HIST24_APR: f64 = 12.0;
const STALE_LIVE_REQUIRED_STREAK: u32 = 6; // 6 consecutive 5-min scans (30 min sustained collapse)
const STALE_LIVE_MIN_EXIT_BASIS_BPS: f64 = -4.0;
const STALE_LIVE_MIN_NET_BASIS_BPS: f64 = -2.0;
const MAX_DEFAULT_RT_FEE_BPS: f64 = 10.0; // Default to <=10bp RT pairs (at least one 0bp Lighter leg)
const HIGH_FEE_MIN_ENTRY_BASIS_BPS: f64 = 8.0; // Allow >10bp RT pair when positive entry basis offsets extra fee
const HIGH_FEE_MIN_HIST24_APR: f64 = 80.0; // ...or durable 24h APR >= 80% justifies >10bp RT fee
const SMART_ROT_MAX_CUR_APR: f64 = 10.0; // Never rotate out of a position still earning >= 10% APR
const SMART_ROT_MIN_EXIT_BASIS_BPS: f64 = -4.0;
const SMART_ROT_MIN_NET_PROFIT_BPS: f64 = 0.0; // Never realize a net loss (funding + net basis <= 0) just to rotate

/// Live + historical funding snapshot for a single (venue, symbol).
#[derive(Debug, Clone, Default)]
pub struct VenueFundingData {
    pub live_apr_pct: f64,
    pub avg24_apr_pct: f64,
    pub avg72_apr_pct: f64,
    pub vol_24h_usd: Option<f64>,
    pub has_hist: bool,
}

/// Active Delta-neutral Carry position persisted in `logs/carry_state.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CarryPosition {
    pub symbol: String,
    pub short_venue: VenueId,
    pub long_venue: VenueId,
    pub qty: f64,
    pub notional_usd: f64,
    pub short_entry_px: f64,
    pub long_entry_px: f64,
    pub entry_basis_bps: f64,
    pub roundtrip_fee_bps: f64,
    pub opened_ts_us: i64,
    pub last_update_ts_us: i64,
    pub last_live_apr_pct: f64,
    pub last_hist24_apr_pct: f64,
    pub last_hist72_apr_pct: f64,
    pub last_exit_basis_bps: f64,
    pub est_cum_funding_usd: f64,
    /// Live single-leg safety telemetry (defaulted for seamless restart compatibility)
    #[serde(default)]
    pub short_move_pct: f64,
    #[serde(default)]
    pub min_liq_dist_pct: Option<f64>,
    #[serde(default)]
    pub min_venue_free_ratio: Option<f64>,
    /// Consecutive 5-min scans where live spread APR fell below `stale_live_apr` (< 3%).
    #[serde(default)]
    pub stale_live_streak: u32,
    /// Only fresh, consecutive readings at or below the severe inversion threshold.
    #[serde(default)]
    pub severe_flip_streak: u32,
    /// Last execution timestamp (open, top-up, or delta-heal) in epoch us; guards Delta-Heal grace window.
    #[serde(default)]
    pub last_trade_ts_us: i64,
    /// Stable lifecycle position ID (created on first open, preserved across add-ons & partial closes).
    #[serde(default)]
    pub position_id: String,
    /// Monotonic version incremented on add-on and partial close (§05).
    #[serde(default)]
    pub version: u64,
}

impl CarryPosition {
    /// Backfill deterministic `position_id` and `version` when loading legacy `carry_state.json`.
    pub fn ensure_identity(&mut self) {
        if self.position_id.trim().is_empty() {
            self.position_id = deterministic_legacy_position_id(
                &self.symbol,
                self.short_venue,
                self.long_venue,
                self.opened_ts_us,
            );
        }
        if self.version == 0 {
            self.version = 1;
        }
    }
}

/// Scanned candidate summary surfaced to logs and the read-only dashboard.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CarryCandidateQuote {
    pub symbol: String,
    #[serde(default = "default_asset_class_crypto")]
    pub asset_class: AssetClass,
    pub short_venue: VenueId,
    pub long_venue: VenueId,
    #[serde(default)]
    pub maker_leg: Option<VenueId>,
    #[serde(default)]
    pub target_notional_usd: f64,
    pub live_apr_pct: f64,
    pub hist24_apr_pct: f64,
    pub hist72_apr_pct: f64,
    pub hist_apr_pct: f64,
    pub composite_apr_pct: f64,
    pub score_apr_pct: f64,
    pub entry_basis_bps: f64,
    #[serde(default)]
    pub max_adverse_basis_bps: f64,
    pub roundtrip_fee_bps: f64,
    pub payback_hours: f64,
    pub short_spread_bps: f64,
    pub long_spread_bps: f64,
    pub short_bid_depth_usd: f64,
    pub long_ask_depth_usd: f64,
    pub min_vol_usd: Option<f64>,
    pub eligible: bool,
    pub reason: String,
}

/// Per-pool margin snapshot persisted in `logs/carry_state.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolMarginSummary {
    pub venue: VenueId,
    pub equity_usd: f64,
    pub free_margin_usd: f64,
    pub free_margin_ratio: f64,
}

/// Actionable cross-pool capital rebalance recommendation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PoolRebalanceAdvice {
    pub from_venue: VenueId,
    pub to_venue: VenueId,
    pub amount_usd: f64,
    pub from_free_ratio: f64,
    pub to_free_ratio: f64,
    pub summary: String,
}

/// Pure dynamic capital-balance ranking adjustment (+/- APR%) favouring idle margin pools
/// over congested pools so capital deploys smoothly across all active venues.
pub fn capital_balance_adjustment_apr(
    short_free_ratio: Option<f64>,
    long_free_ratio: Option<f64>,
    max_bonus_apr: f64,
) -> f64 {
    if max_bonus_apr <= 0.0 {
        return 0.0;
    }
    let min_r = match (short_free_ratio, long_free_ratio) {
        (Some(a), Some(b)) => a.min(b),
        (Some(a), None) | (None, Some(a)) => a,
        (None, None) => return 0.0,
    };
    (((min_r - 0.55) / 0.35) * max_bonus_apr).clamp(-max_bonus_apr, max_bonus_apr)
}

/// Pure cross-pool capital rebalance planner: detects severe margin imbalance (tight pool < 42% free
/// while surplus pool > 68% free with >= 25pp spread) and computes exact transfer amounts ($10 step, >= $50).
pub fn compute_pool_rebalance_plan(pools: &[(VenueId, f64, f64, f64)]) -> Vec<PoolRebalanceAdvice> {
    let active: Vec<(VenueId, f64, f64, f64)> = pools
        .iter()
        .copied()
        .filter(|&(_, eq, _, _)| eq >= 50.0)
        .collect();
    if active.len() < 2 {
        return Vec::new();
    }
    let tot_eq: f64 = active.iter().map(|x| x.1).sum();
    let tot_free: f64 = active.iter().map(|x| x.2).sum();
    if tot_eq <= 1e-6 {
        return Vec::new();
    }
    let target_ratio = (tot_free / tot_eq).clamp(0.45, 0.70);

    let mut donors: Vec<(VenueId, f64, f64, f64)> = active
        .iter()
        .copied()
        .filter(|&(_, _, _, r)| r > 0.68)
        .collect();
    let mut needy: Vec<(VenueId, f64, f64, f64)> = active
        .iter()
        .copied()
        .filter(|&(_, _, _, r)| r < 0.42)
        .collect();
    // Richest donors first, tightest pools first
    donors.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal));
    needy.sort_by(|a, b| a.3.partial_cmp(&b.3).unwrap_or(std::cmp::Ordering::Equal));

    let mut out = Vec::new();
    let mut donor_rem: Vec<f64> = donors
        .iter()
        .map(|&(_, eq, free, _)| {
            // Keep donor >= max(target_ratio, 0.55) free after transfer
            let keep_ratio = target_ratio.max(0.55);
            let keep_free = eq * keep_ratio;
            (free - keep_free).max(0.0)
        })
        .collect();

    for &(to_v, to_eq, to_free, to_r) in &needy {
        // Amount needed to lift `to_v` from `to_free / to_eq` up toward `target_ratio`:
        // (to_free + x) / (to_eq + x) = target_ratio => x = (target_ratio * to_eq - to_free) / (1 - target_ratio)
        let denom = (1.0 - target_ratio).max(0.20);
        let mut need_usd = ((target_ratio * to_eq - to_free) / denom).max(0.0);
        if need_usd < 50.0 {
            continue;
        }
        for (idx, &(from_v, _, _, from_r)) in donors.iter().enumerate() {
            if from_v == to_v || from_r - to_r < 0.25 || donor_rem[idx] < 50.0 {
                continue;
            }
            let xfer = ((need_usd.min(donor_rem[idx]) / 10.0).floor() * 10.0).max(0.0);
            if xfer < 50.0 {
                continue;
            }
            donor_rem[idx] -= xfer;
            need_usd -= xfer;
            out.push(PoolRebalanceAdvice {
                from_venue: from_v,
                to_venue: to_v,
                amount_usd: xfer,
                from_free_ratio: from_r,
                to_free_ratio: to_r,
                summary: format!(
                    "Transfer ~${:.0}: {} ({:.0}% free) -> {} ({:.0}% free)",
                    xfer,
                    from_v.as_str(),
                    from_r * 100.0,
                    to_v.as_str(),
                    to_r * 100.0
                ),
            });
            if need_usd < 50.0 {
                break;
            }
        }
    }
    out
}

/// Persisted portfolio + scanner snapshot (`logs/carry_state.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CarryStateFile {
    pub updated_ts_us: i64,
    pub enabled: bool,
    pub rebalance_interval_sec: u64,
    pub max_active_positions: usize,
    #[serde(default)]
    pub max_equity_positions: usize,
    pub position_notional_usd: f64,
    pub portfolio_notional_usd: f64,
    pub weighted_live_apr_pct: f64,
    pub weighted_hist_apr_pct: f64,
    pub est_daily_usd: f64,
    pub total_est_accrued_usd: f64,
    pub active_positions: Vec<CarryPosition>,
    pub top_candidates: Vec<CarryCandidateQuote>,
    /// Live per-pool margin balances across all active trading pools.
    #[serde(default)]
    pub pool_balances: Vec<PoolMarginSummary>,
    /// Automated cross-pool capital transfer suggestions when margin utilization diverges sharply.
    #[serde(default)]
    pub rebalance_plan: Vec<PoolRebalanceAdvice>,
    /// Live USDT/USD conversion rate used to normalize PopDEX USDT quotes against USDC venues.
    #[serde(default = "default_usdt_usd_rate")]
    pub usdt_usd_rate: f64,
    /// Compact rolling observations for Arcus funding (epoch_sec, apr_pct).
    #[serde(default, skip_serializing)]
    pub arcus_history: HashMap<String, Vec<(i64, f64)>>,
    /// Compact rolling observations for Bulk funding (epoch_sec, apr_pct).
    #[serde(default, skip_serializing)]
    pub bulk_history: HashMap<String, Vec<(i64, f64)>>,
    /// Compact rolling observations for Ondo funding (epoch_sec, apr_pct).
    #[serde(default, skip_serializing)]
    pub ondo_history: HashMap<String, Vec<(i64, f64)>>,
}

/// Summary metrics for `ArbEngine::log_status`.
#[derive(Debug, Clone, Default)]
pub struct CarryStatusSummary {
    pub active_count: usize,
    pub notional_usd: f64,
    pub weighted_apr_pct: f64,
    pub est_daily_usd: f64,
    pub total_accrued_usd: f64,
}

#[derive(Debug, Clone)]
struct HistCacheEntry {
    avg24_apr_pct: f64,
    avg72_apr_pct: f64,
    fetched_ts_us: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitDecision {
    Hold,
    Exit(&'static str),
}

/// Live single-leg anti-liquidation telemetry computed for a Carry position.
#[derive(Debug, Clone, Copy, Default)]
pub struct SingleLegSafetySnapshot {
    pub short_move_pct: f64,
    pub long_move_pct: f64,
    pub min_liq_dist_pct: Option<f64>,
    pub min_venue_free_ratio: Option<f64>,
    pub distressed_venue: Option<VenueId>,
    pub liq_distressed_venue: Option<VenueId>,
}

/// Pure single-leg anti-liquidation guard evaluator (unit-testable, zero I/O).
/// Catches cross-exchange margin exhaustion even when combined Delta-neutral PnL == $0!
/// When a cross-margin venue (e.g. Arcus) returns `liq_px = None` on a Short leg, falls back to a
/// conservative synthetic cross-margin distance `(free_collateral_usd / leg_notional_usd) * 100%`
/// so liquidation protection is NEVER blind (`None`) on short exposure!
#[allow(clippy::too_many_arguments)]
pub fn evaluate_single_leg_safety_with_collateral(
    cfg: &CarryStrategyConfig,
    pos: &CarryPosition,
    short_mark_px: Option<f64>,
    long_mark_px: Option<f64>,
    short_liq_px: Option<f64>,
    long_liq_px: Option<f64>,
    short_free_ratio: Option<f64>,
    long_free_ratio: Option<f64>,
    short_free_usd: Option<f64>,
    long_free_usd: Option<f64>,
) -> (ExitDecision, SingleLegSafetySnapshot) {
    let short_move_pct = match short_mark_px {
        Some(m) if m > 0.0 && pos.short_entry_px > 0.0 => {
            (m - pos.short_entry_px) / pos.short_entry_px * 100.0
        }
        _ => 0.0,
    };
    let long_move_pct = match long_mark_px {
        Some(m) if m > 0.0 && pos.long_entry_px > 0.0 => {
            (m - pos.long_entry_px) / pos.long_entry_px * 100.0
        }
        _ => 0.0,
    };

    let leg_ntl = pos.notional_usd.max(10.0);
    let s_liq_dist = match (short_mark_px, short_liq_px) {
        (Some(m), Some(lp)) if m > 0.0 && lp > 0.0 => Some(((lp - m) / m * 100.0).max(0.0)),
        _ => short_free_usd.map(|f| (f.max(0.0) / leg_ntl * 100.0).min(9999.0)),
    };
    let l_liq_dist = match (long_mark_px, long_liq_px) {
        (Some(m), Some(lp)) if m > 0.0 && lp > 0.0 => Some(((m - lp) / m * 100.0).max(0.0)),
        // For a long leg, if free collateral < leg notional (effective leverage > 1x), compute synthetic floor too
        _ => long_free_usd
            .filter(|&f| f < leg_ntl)
            .map(|f| (f.max(0.0) / leg_ntl * 100.0).min(99.9)),
    };
    let (min_liq_dist_pct, liq_venue) = match (s_liq_dist, l_liq_dist) {
        (Some(a), Some(b)) => {
            if a <= b {
                (Some(a), Some(pos.short_venue))
            } else {
                (Some(b), Some(pos.long_venue))
            }
        }
        (Some(a), None) => (Some(a), Some(pos.short_venue)),
        (None, Some(b)) => (Some(b), Some(pos.long_venue)),
        (None, None) => (None, None),
    };
    let liq_distressed_venue = match (min_liq_dist_pct, liq_venue) {
        (Some(d), Some(v)) if cfg.min_liq_distance_pct > 0.0 && d < cfg.min_liq_distance_pct => {
            Some(v)
        }
        _ => None,
    };

    let (min_venue_free_ratio, distressed_venue) = match (short_free_ratio, long_free_ratio) {
        (Some(a), Some(b)) => {
            if a <= b {
                (Some(a), if a < cfg.emergency_free_margin_ratio { Some(pos.short_venue) } else { None })
            } else {
                (Some(b), if b < cfg.emergency_free_margin_ratio { Some(pos.long_venue) } else { None })
            }
        }
        (Some(a), None) => (
            Some(a),
            if a < cfg.emergency_free_margin_ratio { Some(pos.short_venue) } else { None },
        ),
        (None, Some(b)) => (
            Some(b),
            if b < cfg.emergency_free_margin_ratio { Some(pos.long_venue) } else { None },
        ),
        (None, None) => (None, None),
    };

    let snap = SingleLegSafetySnapshot {
        short_move_pct,
        long_move_pct,
        min_liq_dist_pct,
        min_venue_free_ratio,
        distressed_venue,
        liq_distressed_venue,
    };

    // 1. Short-leg parabolic squeeze guard (caps short loss long before liquidation)
    if cfg.max_adverse_move_pct > 0.0 && short_move_pct >= cfg.max_adverse_move_pct {
        return (ExitDecision::Exit("short_squeeze_guard"), snap);
    }
    // 2. Long-leg crash guard
    if cfg.max_adverse_move_pct > 0.0 && long_move_pct <= -cfg.max_adverse_move_pct {
        return (ExitDecision::Exit("long_crash_guard"), snap);
    }
    // 3. Authoritative on-chain (or synthetic cross-margin) liquidation distance guard
    if let Some(d) = min_liq_dist_pct {
        if cfg.min_liq_distance_pct > 0.0 && d < cfg.min_liq_distance_pct {
            return (ExitDecision::Exit("liq_distance_guard"), snap);
        }
    }
    // 4. Venue free margin exhaustion guard
    if distressed_venue.is_some() {
        return (ExitDecision::Exit("low_venue_margin_guard"), snap);
    }

    (ExitDecision::Hold, snap)
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_single_leg_safety(
    cfg: &CarryStrategyConfig,
    pos: &CarryPosition,
    short_mark_px: Option<f64>,
    long_mark_px: Option<f64>,
    short_liq_px: Option<f64>,
    long_liq_px: Option<f64>,
    short_free_ratio: Option<f64>,
    long_free_ratio: Option<f64>,
) -> (ExitDecision, SingleLegSafetySnapshot) {
    evaluate_single_leg_safety_with_collateral(
        cfg,
        pos,
        short_mark_px,
        long_mark_px,
        short_liq_px,
        long_liq_px,
        short_free_ratio,
        long_free_ratio,
        None,
        None,
    )
}

/// Critical liquidation distance (%) below which ALL breaching positions unwind immediately without per-venue throttling.
pub const CRITICAL_LIQ_DIST_PCT: f64 = 15.0;
/// Pre-entry headroom buffer (%) kept above `min_liq_distance_pct` so opening a position never trips `liq_distance_guard` seconds later.
pub const ENTRY_LIQ_HEADROOM_BUFFER_PCT: f64 = 10.0;

/// Normalize venues that share a unified collateral pool (`HlMain` + `EntropyIo` + `HlXyz`).
#[inline]
pub fn canonical_pool_venue(v: VenueId) -> VenueId {
    if v.is_hl_unified() {
        VenueId::EntropyIo
    } else {
        v
    }
}

/// Priority score for selecting which SINGLE position to unwind first on a venue experiencing a
/// moderate `liq_distance_guard` breach (`CRITICAL_LIQ_DIST_PCT <= liq_dist < min_liq_distance_pct`).
/// Higher score = unwind FIRST: prefers adverse/losing legs, newly opened low-accrued legs, and
/// lower-APR legs so releasing one position restores pool liquidation headroom without killing high-APR winners.
pub fn liq_unwind_priority_score(
    pos: &CarryPosition,
    snap: &SingleLegSafetySnapshot,
    distressed_venue: VenueId,
    now_us_val: i64,
) -> f64 {
    let adverse_move_pct = if distressed_venue == pos.short_venue {
        snap.short_move_pct
    } else {
        -snap.long_move_pct
    };
    let age_secs = (now_us_val - pos.opened_ts_us).max(0) / 1_000_000;
    let young_bonus = if age_secs < 600 { 25.0 } else { 0.0 };
    adverse_move_pct * 2.0
        - pos.last_live_apr_pct.clamp(-50.0, 120.0) * 0.5
        - pos.est_cum_funding_usd.max(0.0) * 10.0
        + young_bonus
}

/// Merges `liq_distressed` and `margin_distressed` into `immediate_exits` using a SINGLE shared
/// `relieved_pools` set so any distressed collateral pool unwinds AT MOST ONE position per 15s cycle
/// across BOTH `liq_distance_guard` and `low_venue_margin_guard` (preventing same-cycle double-kills
/// on stale pre-close margin snapshots, e.g. AAVE + CASHCAT both dumping on Lighter-RH 0.1ms apart).
pub fn merge_throttled_pool_safety_exits(
    immediate_exits: &mut Vec<(CarryPosition, &'static str, SingleLegSafetySnapshot)>,
    liq_distressed: HashMap<VenueId, (f64, CarryPosition, SingleLegSafetySnapshot)>,
    margin_distressed: HashMap<VenueId, (f64, CarryPosition, SingleLegSafetySnapshot)>,
) {
    let mut relieved_pools: HashSet<VenueId> = HashSet::new();
    for (p, _, _) in immediate_exits.iter() {
        relieved_pools.insert(canonical_pool_venue(p.short_venue));
        relieved_pools.insert(canonical_pool_venue(p.long_venue));
    }

    let mut liq_items: Vec<(VenueId, f64, CarryPosition, SingleLegSafetySnapshot)> = liq_distressed
        .into_iter()
        .map(|(pk, (prio, pos, snap))| (pk, prio, pos, snap))
        .collect();
    liq_items.sort_by(|a, b| b.1.total_cmp(&a.1));
    for (pool_key, _, pos, snap) in liq_items {
        if relieved_pools.contains(&pool_key) {
            continue;
        }
        if immediate_exits.iter().any(|(p, _, _)| p.symbol == pos.symbol) {
            continue;
        }
        relieved_pools.insert(canonical_pool_venue(pos.short_venue));
        relieved_pools.insert(canonical_pool_venue(pos.long_venue));
        immediate_exits.push((pos, "liq_distance_guard", snap));
    }

    let mut margin_items: Vec<(VenueId, f64, CarryPosition, SingleLegSafetySnapshot)> =
        margin_distressed
            .into_iter()
            .map(|(pk, (prio, pos, snap))| (pk, prio, pos, snap))
            .collect();
    margin_items.sort_by(|a, b| b.1.total_cmp(&a.1));
    for (pool_key, _, pos, snap) in margin_items {
        if relieved_pools.contains(&pool_key) {
            continue;
        }
        if immediate_exits.iter().any(|(p, _, _)| p.symbol == pos.symbol) {
            continue;
        }
        relieved_pools.insert(canonical_pool_venue(pos.short_venue));
        relieved_pools.insert(canonical_pool_venue(pos.long_venue));
        immediate_exits.push((pos, "low_venue_margin_guard", snap));
    }
}

/// The live fallback divides free collateral by the entire leg, including earlier fills.
/// Only the new order consumes additional IM. Other legs without a liquidation price
/// also rely on this pool's free collateral, so protect the largest of those legs.
fn incremental_collateral_cap(
    free_usd: f64,
    pool_im_rate: f64,
    existing_leg_usd: f64,
    largest_other_synthetic_usd: f64,
    min_liq_distance_pct: f64,
) -> f64 {
    if min_liq_distance_pct <= 0.0 {
        return f64::INFINITY;
    }
    if !free_usd.is_finite() || !pool_im_rate.is_finite() || pool_im_rate <= 0.0
        || !existing_leg_usd.is_finite() || existing_leg_usd < 0.0
        || !largest_other_synthetic_usd.is_finite() || !min_liq_distance_pct.is_finite()
    {
        return 0.0;
    }
    let ratio = (min_liq_distance_pct + ENTRY_LIQ_HEADROOM_BUFFER_PCT) / 100.0;
    // free - IM * add >= ratio * max(existing + add, largest_other)
    let own_cap = (free_usd - ratio * existing_leg_usd) / (pool_im_rate + ratio);
    let other_cap = (free_usd - ratio * largest_other_synthetic_usd) / pool_im_rate;
    own_cap.min(other_cap).max(0.0)
}

/// Compute the maximum incremental per-leg notional (`<= desired_notional`) a venue can accept
/// while guaranteeing post-open liquidation distance remains safely above `min_liq_distance_pct`
/// (using default 20% IMR).
#[allow(clippy::too_many_arguments)]
pub fn max_notional_for_liq_headroom(
    venue: VenueId,
    equity_usd: f64,
    free_usd: f64,
    cur_gross_ntl: f64,
    cur_same_side_ntl: f64,
    desired_notional: f64,
    min_notional: f64,
    min_liq_distance_pct: f64,
) -> f64 {
    max_notional_for_liq_headroom_with_imr(
        venue,
        equity_usd,
        free_usd,
        cur_gross_ntl,
        cur_same_side_ntl,
        desired_notional,
        min_notional,
        min_liq_distance_pct,
        0.20,
    )
}

/// Compute the maximum incremental per-leg notional (`<= desired_notional`) using the leg's real
/// initial margin rate (`im_rate`, e.g. `0.50` on Lighter-RH, `0.333` on 3x HL/CASHCAT).
#[allow(clippy::too_many_arguments)]
pub fn max_notional_for_liq_headroom_with_imr(
    venue: VenueId,
    equity_usd: f64,
    free_usd: f64,
    cur_gross_ntl: f64,
    cur_same_side_ntl: f64,
    desired_notional: f64,
    min_notional: f64,
    min_liq_distance_pct: f64,
    im_rate: f64,
) -> f64 {
    if desired_notional <= 0.0 || min_notional <= 0.0 {
        return 0.0;
    }
    if min_liq_distance_pct <= 0.0 || equity_usd <= 1e-6 {
        return desired_notional;
    }
    let eff_im = if im_rate.is_finite() {
        im_rate.clamp(0.20, 1.0)
    } else {
        0.25
    };
    let req_ratio = (min_liq_distance_pct + ENTRY_LIQ_HEADROOM_BUFFER_PCT) / 100.0;
    let min_ratio = min_liq_distance_pct / 100.0;
    let mut cap = desired_notional;

    // 1. Single-leg synthetic cushion after real IM reservation
    let cap_free = (free_usd.max(0.0) / (eff_im + req_ratio)).max(0.0);
    cap = cap.min(cap_free);

    // 2. Bulk portfolio-wide uniform cross-margin liq formula (mmr ~8% of gross notional)
    if venue == VenueId::Bulk {
        let max_total_gross = equity_usd / (req_ratio + 0.08);
        let cap_bulk = (max_total_gross - cur_gross_ntl.max(0.0)).max(0.0);
        cap = cap.min(cap_bulk);
    }

    // 3. Directional same-side correlated crash guard (all venues)
    //    High-IMR assets also carry elevated maintenance margin (e.g. CASHCAT mmf=20% on Lighter).
    let add_mmr = (eff_im * 0.4).max(0.05);
    let numer = equity_usd - 0.05 * cur_gross_ntl.max(0.0) - min_ratio * cur_same_side_ntl.max(0.0);
    let cap_dir = (numer / (min_ratio + add_mmr)).max(0.0);
    cap = cap.min(cap_dir);

    let safe = ((cap * 0.98) / 10.0).floor() * 10.0;
    if safe >= min_notional {
        safe.min(desired_notional)
    } else {
        0.0
    }
}

/// Pre-entry gate counterpart of `max_notional_for_liq_headroom` (default 20% IMR).
pub fn check_post_open_liq_headroom(
    venue: VenueId,
    equity_usd: f64,
    free_usd: f64,
    cur_gross_ntl: f64,
    cur_same_side_ntl: f64,
    add_notional: f64,
    min_liq_distance_pct: f64,
) -> Result<(), &'static str> {
    check_post_open_liq_headroom_with_imr(
        venue,
        equity_usd,
        free_usd,
        cur_gross_ntl,
        cur_same_side_ntl,
        add_notional,
        min_liq_distance_pct,
        0.20,
    )
}

/// Pre-entry gate counterpart of `max_notional_for_liq_headroom_with_imr`: rejects entries whose
/// projected post-open cross-margin liquidation distance would approach or breach `min_liq_distance_pct`.
#[allow(clippy::too_many_arguments)]
pub fn check_post_open_liq_headroom_with_imr(
    venue: VenueId,
    equity_usd: f64,
    free_usd: f64,
    cur_gross_ntl: f64,
    cur_same_side_ntl: f64,
    add_notional: f64,
    min_liq_distance_pct: f64,
    im_rate: f64,
) -> Result<(), &'static str> {
    if min_liq_distance_pct <= 0.0 || equity_usd <= 1e-6 || add_notional <= 1e-6 {
        return Ok(());
    }
    let eff_im = if im_rate.is_finite() {
        im_rate.clamp(0.20, 1.0)
    } else {
        0.25
    };
    let req_ratio = (min_liq_distance_pct + ENTRY_LIQ_HEADROOM_BUFFER_PCT) / 100.0;
    let min_ratio = min_liq_distance_pct / 100.0;

    let free_after = free_usd - eff_im * add_notional;
    if free_after / add_notional < req_ratio {
        return Err("low_post_open_liq_headroom");
    }
    let proj_gross = cur_gross_ntl.max(0.0) + add_notional;
    if venue == VenueId::Bulk {
        let proj_bulk_liq = (equity_usd - 0.08 * proj_gross) / proj_gross;
        if proj_bulk_liq < req_ratio {
            return Err("low_post_open_bulk_liq_dist");
        }
    }
    let add_mmr = (eff_im * 0.4).max(0.05);
    let proj_same = cur_same_side_ntl.max(0.0) + add_notional;
    let proj_dir_liq = (equity_usd - 0.05 * cur_gross_ntl.max(0.0) - add_mmr * add_notional) / proj_same;
    if proj_dir_liq < min_ratio {
        return Err("low_post_open_directional_liq_dist");
    }
    Ok(())
}

/// Pure scoring function for a `(short_venue, long_venue)` Carry pair (unit-testable, Taker-Taker defaults).
#[allow(clippy::too_many_arguments)]
pub fn score_carry_pair(
    cfg: &CarryStrategyConfig,
    symbol: &str,
    short_venue: VenueId,
    long_venue: VenueId,
    short_f: &VenueFundingData,
    long_f: &VenueFundingData,
    short_bid: f64,
    long_ask: f64,
    short_spread_bps: f64,
    long_spread_bps: f64,
    short_bid_depth_usd: f64,
    long_ask_depth_usd: f64,
    short_taker_fee_bps: f64,
    long_taker_fee_bps: f64,
) -> CarryCandidateQuote {
    score_carry_pair_with_exec(
        cfg,
        symbol,
        AssetClass::Crypto,
        short_venue,
        long_venue,
        short_f,
        long_f,
        short_bid,
        short_bid,
        long_ask,
        long_ask,
        short_spread_bps,
        long_spread_bps,
        short_bid_depth_usd,
        long_ask_depth_usd,
        short_taker_fee_bps,
        short_taker_fee_bps,
        long_taker_fee_bps,
        long_taker_fee_bps,
    )
}

#[derive(Debug, Clone, Copy)]
struct ExtremeFundingRisk {
    bleeding_leg_apr: f64,
    #[allow(dead_code)]
    gross_abs_apr: f64,
    two_sided_extreme: bool,
    deep_bleeding: bool,
    score_mult: f64,
}

fn evaluate_extreme_funding_risk(
    cfg: &CarryStrategyConfig,
    short_live_apr: f64,
    long_live_apr: f64,
) -> ExtremeFundingRisk {
    let bleeding_leg_apr = (-short_live_apr).max(0.0).max(long_live_apr.max(0.0));
    let gross_abs_apr = short_live_apr.abs() + long_live_apr.abs();

    let warn_bleed = cfg.bleeding_leg_warn_apr_pct.max(1.0);
    let deep_bleed = cfg.deep_bleeding_leg_apr_pct.max(warn_bleed);
    let two_sided_extreme = bleeding_leg_apr > warn_bleed;
    let deep_bleeding = bleeding_leg_apr >= deep_bleed;

    // 1. Progressive paying-leg bleeding discount:
    //    Starts at 0.65x above warn_bleed (default 40%), decaying smoothly as bleeding deepens
    //    (e.g. 50% -> 0.58x, 70% -> 0.47x, 120% -> 0.33x, 142% -> 0.29x).
    let bleed_mult = if two_sided_extreme {
        (0.65 / (1.0 + (bleeding_leg_apr - warn_bleed) / 80.0)).clamp(0.20, 0.65)
    } else {
        1.0
    };

    // 2. Two-sided gross absolute funding volatility haircut (`|short| + |long|`):
    //    Stronger when we have a meaningful paying leg (>15% APR, same-sign extreme funding),
    //    gentler when both legs collect (> warn + 90%, avoiding penalizing clean collect-both-legs gems).
    let gross_mult = if cfg.gross_funding_warn_apr_pct > 0.0 {
        if bleeding_leg_apr > 15.0 && gross_abs_apr > cfg.gross_funding_warn_apr_pct {
            (1.0 / (1.0 + (gross_abs_apr - cfg.gross_funding_warn_apr_pct) / 200.0)).clamp(0.45, 1.0)
        } else if gross_abs_apr > cfg.gross_funding_warn_apr_pct + 90.0 {
            let excess = gross_abs_apr - (cfg.gross_funding_warn_apr_pct + 90.0);
            (1.0 / (1.0 + excess / 500.0)).clamp(0.75, 1.0)
        } else {
            1.0
        }
    } else {
        1.0
    };

    ExtremeFundingRisk {
        bleeding_leg_apr,
        gross_abs_apr,
        two_sided_extreme,
        deep_bleeding,
        score_mult: (bleed_mult * gross_mult).clamp(0.15, 1.0),
    }
}

/// Execution-aware scoring function supporting L2 VWAP impact-aware Maker leg selection,
/// progressive two-sided extreme bleeding-leg / gross-funding risk discounting, and
/// idle-pool-aware dynamic adverse entry-basis tolerance.
#[allow(clippy::too_many_arguments)]
pub fn score_carry_pair_with_exec_impact_and_pool(
    cfg: &CarryStrategyConfig,
    symbol: &str,
    asset_class: AssetClass,
    short_venue: VenueId,
    long_venue: VenueId,
    short_f: &VenueFundingData,
    long_f: &VenueFundingData,
    short_bid: f64,
    short_ask: f64,
    long_bid: f64,
    long_ask: f64,
    short_spread_bps: f64,
    long_spread_bps: f64,
    short_bid_depth_usd: f64,
    long_ask_depth_usd: f64,
    short_maker_fee_bps: f64,
    short_taker_fee_bps: f64,
    long_maker_fee_bps: f64,
    long_taker_fee_bps: f64,
    short_taker_impact_bps: f64,
    long_taker_impact_bps: f64,
    has_idle_pool: bool,
) -> CarryCandidateQuote {
    let live_apr = short_f.live_apr_pct - long_f.live_apr_pct;
    let hist24 = short_f.avg24_apr_pct - long_f.avg24_apr_pct;
    let hist72 = short_f.avg72_apr_pct - long_f.avg72_apr_pct;
    let hist_apr = 0.65 * hist24 + 0.35 * hist72;
    let composite_apr = 0.5 * live_apr + 0.5 * hist_apr;

    let maker_choice = if cfg.maker_exec_enabled {
        choose_maker_leg_with_impact(
            short_venue,
            long_venue,
            short_maker_fee_bps,
            short_taker_fee_bps,
            long_maker_fee_bps,
            long_taker_fee_bps,
            short_spread_bps,
            long_spread_bps,
            short_taker_impact_bps,
            long_taker_impact_bps,
        )
    } else {
        None
    };

    let maker_leg = match maker_choice {
        Some(true) => Some(short_venue),
        Some(false) => Some(long_venue),
        None => None,
    };

    // Conservative execution prices: Maker leg assumes midpoint fill (half-spread capture),
    // while Taker hedge leg uses L2 VWAP price (already passed in `short_bid` / `long_ask`).
    let eff_short_px = match maker_choice {
        Some(true) if short_bid > 0.0 && short_ask > 0.0 => 0.5 * (short_bid + short_ask),
        _ => short_bid,
    };
    let eff_long_px = match maker_choice {
        Some(false) if long_bid > 0.0 && long_ask > 0.0 => 0.5 * (long_bid + long_ask),
        _ => long_ask,
    };

    let entry_basis_bps = if eff_short_px > 0.0 && eff_long_px > 0.0 {
        (eff_short_px / eff_long_px - 1.0) * 1e4
    } else {
        -999.0
    };

    let roundtrip_fee_bps = match maker_choice {
        Some(true) => 2.0 * (short_maker_fee_bps + long_taker_fee_bps),
        Some(false) => 2.0 * (short_taker_fee_bps + long_maker_fee_bps),
        None => 2.0 * (short_taker_fee_bps + long_taker_fee_bps),
    };
    let est_cost_bps = (roundtrip_fee_bps - entry_basis_bps).max(0.0);
    let net_entry_basis_bps = entry_basis_bps - roundtrip_fee_bps;
    let hourly_carry_bps = composite_apr.max(0.0) * 100.0 / HOURS_PER_YEAR;
    let payback_hours = if est_cost_bps <= 1e-6 {
        0.0
    } else if hourly_carry_bps > 1e-6 {
        est_cost_bps / hourly_carry_bps
    } else {
        9999.0
    };
    // Fee- and basis-adjusted 7-day annualized ranking score (lifted positive basis cap to +45bp for basis-carry hybrid)
    let net_7d_drag_apr =
        (roundtrip_fee_bps - entry_basis_bps.clamp(-25.0, 45.0)) / 100.0 * (365.0 / 7.0);
    // Progressive two-sided extreme funding risk penalty:
    // Penalizes pairs where our paying leg bleeds deeply (e.g. short < -50% or long > +50%)
    // or gross two-sided absolute funding (`|short| + |long|`) is extreme, so fragile spreads
    // like WLFI (-142% vs -171% for +29% net) cannot sneak in and invert into -80% bleeding.
    let extreme_risk =
        evaluate_extreme_funding_risk(cfg, short_f.live_apr_pct, long_f.live_apr_pct);
    let raw_score_apr = composite_apr - net_7d_drag_apr;
    let score_apr = if raw_score_apr > 0.0 {
        raw_score_apr * extreme_risk.score_mult
    } else {
        raw_score_apr
    };
    let eff_max_payback_h = if extreme_risk.two_sided_extreme {
        cfg.max_payback_hours.min(12.0)
    } else {
        cfg.max_payback_hours
    };
    let eff_max_hist_payback_h = eff_max_payback_h * 1.5;
    let hist_hourly_bps = hist_apr.max(0.0) * 100.0 / HOURS_PER_YEAR;
    let hist_payback_hours = if est_cost_bps <= 1e-6 {
        0.0
    } else if hist_hourly_bps > 1e-6 {
        est_cost_bps / hist_hourly_bps
    } else {
        9999.0
    };
    let eff_max_adverse_basis_bps = effective_max_entry_adverse_basis_bps_for_pool(
        cfg,
        roundtrip_fee_bps,
        hist_apr,
        extreme_risk.bleeding_leg_apr,
        has_idle_pool,
    );

    let min_vol_usd = match (short_f.vol_24h_usd, long_f.vol_24h_usd) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    let mut target_notional_usd = target_notional_for_apr(cfg, composite_apr, hist_apr);
    // Cap sizing to low-APR tier when paying leg is deeply bleeding (>= 50% APR).
    if extreme_risk.deep_bleeding && cfg.low_apr_notional_usd > 0.0 {
        target_notional_usd = target_notional_usd.min(cfg.low_apr_notional_usd);
    }
    // Maker leg provides liquidity (wider passive spread up to 25bp is acceptable & profitable);
    // Taker leg crosses the book and stays strictly capped at max_leg_spread_bps & full depth.
    let short_max_spread = if maker_choice == Some(true) {
        cfg.max_leg_spread_bps.max(25.0)
    } else {
        cfg.max_leg_spread_bps
    };
    let long_max_spread = if maker_choice == Some(false) {
        cfg.max_leg_spread_bps.max(25.0)
    } else {
        cfg.max_leg_spread_bps
    };
    let req_short_depth = if maker_choice == Some(true) {
        target_notional_usd * 0.50
    } else {
        target_notional_usd * 1.25
    };
    let req_long_depth = if maker_choice == Some(false) {
        target_notional_usd * 0.50
    } else {
        target_notional_usd * 1.25
    };

    // Basis-Carry Hybrid trigger: immediate locked-in net positive basis protected by positive funding tailwind!
    let basis_hybrid_ok = cfg.basis_entry_min_net_bps > 0.0
        && net_entry_basis_bps >= cfg.basis_entry_min_net_bps
        && live_apr >= cfg.basis_entry_min_live_apr_pct
        && hist_apr >= cfg.basis_entry_min_hist_apr_pct;

    let hard_bleed_breach = cfg.max_bleeding_leg_apr_pct > 0.0
        && extreme_risk.bleeding_leg_apr > cfg.max_bleeding_leg_apr_pct;
    let min_spread_for_bleed =
        if extreme_risk.deep_bleeding && cfg.bleeding_leg_min_spread_ratio > 0.0 {
            extreme_risk.bleeding_leg_apr * cfg.bleeding_leg_min_spread_ratio
        } else {
            0.0
        };
    let min_comp_for_bleed = min_spread_for_bleed * 0.75;
    let bleed_ratio_breach = min_spread_for_bleed > 0.0
        && (live_apr < min_spread_for_bleed || composite_apr < min_comp_for_bleed);

    let mut reason = "ok".to_string();
    let mut eligible = true;
    let max_default_rt_fee = if cfg.max_default_rt_fee_bps > 0.0 {
        cfg.max_default_rt_fee_bps
    } else {
        MAX_DEFAULT_RT_FEE_BPS
    };

    if !cfg.entry_allowed_venues.is_empty()
        && (!cfg.entry_allowed_venues.contains(&short_venue)
            || !cfg.entry_allowed_venues.contains(&long_venue))
    {
        eligible = false;
        reason = "venue_paused_entry".to_string();
    } else if !basis_hybrid_ok && live_apr < cfg.min_entry_apr_pct {
        eligible = false;
        reason = format!("live_apr<{:.0}%", cfg.min_entry_apr_pct);
    } else if !basis_hybrid_ok && hist_apr < cfg.min_hist_apr_pct {
        eligible = false;
        reason = format!("hist_apr<{:.0}%", cfg.min_hist_apr_pct);
    } else if !basis_hybrid_ok
        && cfg.min_hist72_apr_pct > 0.0
        && short_f.has_hist
        && long_f.has_hist
        && hist72 < cfg.min_hist72_apr_pct
        && !(hist24 >= 80.0 && hist72 >= 0.0)
    {
        eligible = false;
        reason = format!("hist72<{:.0}%", cfg.min_hist72_apr_pct);
    } else if hard_bleed_breach {
        eligible = false;
        reason = format!(
            "bleed_leg>{:.0}%({:.0}%)",
            cfg.max_bleeding_leg_apr_pct, extreme_risk.bleeding_leg_apr
        );
    } else if bleed_ratio_breach {
        eligible = false;
        reason = format!(
            "bleed_ratio({:.0}%/{:.0}%)",
            live_apr.min(composite_apr),
            extreme_risk.bleeding_leg_apr
        );
    } else if entry_basis_bps < -eff_max_adverse_basis_bps - 1e-6 {
        eligible = false;
        let disp = if eff_max_adverse_basis_bps <= 1e-6 {
            0.0
        } else {
            -eff_max_adverse_basis_bps
        };
        reason = format!("basis<{:.1}bp", disp);
    } else if !basis_hybrid_ok
        && roundtrip_fee_bps > max_default_rt_fee
        && entry_basis_bps < HIGH_FEE_MIN_ENTRY_BASIS_BPS
        && hist24 < HIGH_FEE_MIN_HIST24_APR
    {
        eligible = false;
        reason = format!("high_fee({:.1}bp)", roundtrip_fee_bps);
    } else if !basis_hybrid_ok
        && cfg.min_hist72_apr_pct > 0.0
        && roundtrip_fee_bps > max_default_rt_fee
        && payback_hours > eff_max_payback_h.min(18.0)
    {
        eligible = false;
        reason = format!("high_fee_pb>{:.0}h", eff_max_payback_h.min(18.0));
    } else if payback_hours > eff_max_payback_h {
        eligible = false;
        reason = format!("payback>{:.0}h", eff_max_payback_h);
    } else if !basis_hybrid_ok && hist_payback_hours > eff_max_hist_payback_h {
        eligible = false;
        reason = format!("hist_pb>{:.0}h", eff_max_hist_payback_h);
    } else if short_spread_bps > short_max_spread || long_spread_bps > long_max_spread {
        eligible = false;
        reason = format!("spread>{:.0}bp", cfg.max_leg_spread_bps);
    } else if short_bid_depth_usd < req_short_depth || long_ask_depth_usd < req_long_depth {
        eligible = false;
        reason = format!("depth<${:.0}", req_short_depth.max(req_long_depth));
    } else if let Some(v) = min_vol_usd {
        if v < cfg.min_24h_vol_usd {
            eligible = false;
            reason = format!("vol<${:.0}k", cfg.min_24h_vol_usd / 1000.0);
        }
    }
    if eligible && basis_hybrid_ok && (live_apr < cfg.min_entry_apr_pct || hist_apr < cfg.min_hist_apr_pct) {
        reason = format!("ok_basis(+{:.1}bp)", net_entry_basis_bps);
    }

    CarryCandidateQuote {
        symbol: symbol.to_string(),
        asset_class,
        short_venue,
        long_venue,
        maker_leg,
        target_notional_usd,
        live_apr_pct: live_apr,
        hist24_apr_pct: hist24,
        hist72_apr_pct: hist72,
        hist_apr_pct: hist_apr,
        composite_apr_pct: composite_apr,
        score_apr_pct: score_apr,
        entry_basis_bps,
        max_adverse_basis_bps: eff_max_adverse_basis_bps,
        roundtrip_fee_bps,
        payback_hours,
        short_spread_bps,
        long_spread_bps,
        short_bid_depth_usd,
        long_ask_depth_usd,
        min_vol_usd,
        eligible,
        reason,
    }
}

/// Backward-compatible wrapper assuming `has_idle_pool = false`.
#[allow(clippy::too_many_arguments)]
pub fn score_carry_pair_with_exec_and_impact(
    cfg: &CarryStrategyConfig,
    symbol: &str,
    asset_class: AssetClass,
    short_venue: VenueId,
    long_venue: VenueId,
    short_f: &VenueFundingData,
    long_f: &VenueFundingData,
    short_bid: f64,
    short_ask: f64,
    long_bid: f64,
    long_ask: f64,
    short_spread_bps: f64,
    long_spread_bps: f64,
    short_bid_depth_usd: f64,
    long_ask_depth_usd: f64,
    short_maker_fee_bps: f64,
    short_taker_fee_bps: f64,
    long_maker_fee_bps: f64,
    long_taker_fee_bps: f64,
    short_taker_impact_bps: f64,
    long_taker_impact_bps: f64,
) -> CarryCandidateQuote {
    score_carry_pair_with_exec_impact_and_pool(
        cfg,
        symbol,
        asset_class,
        short_venue,
        long_venue,
        short_f,
        long_f,
        short_bid,
        short_ask,
        long_bid,
        long_ask,
        short_spread_bps,
        long_spread_bps,
        short_bid_depth_usd,
        long_ask_depth_usd,
        short_maker_fee_bps,
        short_taker_fee_bps,
        long_maker_fee_bps,
        long_taker_fee_bps,
        short_taker_impact_bps,
        long_taker_impact_bps,
        false,
    )
}

/// Backward-compatible wrapper assuming 0bp extra multi-level L2 impact.
#[allow(clippy::too_many_arguments)]
pub fn score_carry_pair_with_exec(
    cfg: &CarryStrategyConfig,
    symbol: &str,
    asset_class: AssetClass,
    short_venue: VenueId,
    long_venue: VenueId,
    short_f: &VenueFundingData,
    long_f: &VenueFundingData,
    short_bid: f64,
    short_ask: f64,
    long_bid: f64,
    long_ask: f64,
    short_spread_bps: f64,
    long_spread_bps: f64,
    short_bid_depth_usd: f64,
    long_ask_depth_usd: f64,
    short_maker_fee_bps: f64,
    short_taker_fee_bps: f64,
    long_maker_fee_bps: f64,
    long_taker_fee_bps: f64,
) -> CarryCandidateQuote {
    score_carry_pair_with_exec_and_impact(
        cfg,
        symbol,
        asset_class,
        short_venue,
        long_venue,
        short_f,
        long_f,
        short_bid,
        short_ask,
        long_bid,
        long_ask,
        short_spread_bps,
        long_spread_bps,
        short_bid_depth_usd,
        long_ask_depth_usd,
        short_maker_fee_bps,
        short_taker_fee_bps,
        long_maker_fee_bps,
        long_taker_fee_bps,
        0.0,
        0.0,
    )
}

/// Pure exit decision evaluator (unit-testable).
/// Returns `true` ONLY for genuine liquidation / insolvency safety emergencies that MUST execute
/// immediately via dual-Taker IOC regardless of exit basis.
/// Funding-flip exits (`funding_flip`, `funding_flip_severe`) are NOT liquidation emergencies:
/// paying 0.1–0.6 bp/hr of temporary negative funding while waiting for passive Maker basis
/// convergence is vastly cheaper than dumping dual-Taker at -15..-30bp and giving back earned carry!
#[inline]
pub fn is_emergency_exit_reason(reason: &str) -> bool {
    matches!(
        reason,
        "short_squeeze_guard"
            | "long_crash_guard"
            | "liq_distance_guard"
            | "low_venue_margin_guard"
    )
}

/// Non-liquidation exits (`apr_decay`, `apr_decay_live`, `apr_decay_zombie`, `smart_rotation`,
/// `basis_take_profit`, `low_apr_take_profit`, `funding_flip`, `funding_flip_severe`) must NEVER fallback to dual-Taker IOC
/// after a Maker timeout — waiting for basis convergence protects earned funding!
/// Only genuine liquidation-safety emergencies may execute/fallback via dual-Taker IOC.
#[inline]
pub fn allow_taker_fallback_on_close(reason: &str, cfg_fallback: bool) -> bool {
    is_emergency_exit_reason(reason) && cfg_fallback
}

/// Returns `true` during the `:50–:59` minute window right before top-of-hour (`XX:00:00`) funding settlement
/// on discrete 1h venues (HL / PopDEX / Lighter). Non-emergency positive-funding soft exits wait until after `:00:00`
/// so we don't forfeit an imminent hourly funding payout!
#[inline]
pub fn is_top_of_hour_funding_window(now_us_val: i64) -> bool {
    let sec_in_hour = (now_us_val.max(0) / 1_000_000) % 3600;
    sec_in_hour >= 50 * 60
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_carry_exit(
    cfg: &CarryStrategyConfig,
    pos: &CarryPosition,
    now_us_val: i64,
    live_spread_apr: f64,
    hist24_spread_apr: f64,
    exit_basis_bps: f64,
    best_alt: Option<&CarryCandidateQuote>,
    portfolio_full: bool,
) -> ExitDecision {
    let held_hours = (now_us_val - pos.opened_ts_us).max(0) as f64 / 3_600_000_000.0;

    // 1. Immediate hard flip exit: funding inverted sharply and 24h average is already negative
    if live_spread_apr <= cfg.flip_exit_apr_pct && hist24_spread_apr < 0.0 {
        return ExitDecision::Exit("funding_flip");
    }

    // 1b. Severe persistent funding-flip exit: catches sudden inversions like WLFI (-80.5% live)
    //     even while lagging 24h history is still positive, once live funding stays deeply inverted
    //     for >= `severe_flip_min_streak` consecutive scans (default 12 scans = 60 min).
    if cfg.severe_flip_exit_apr_pct < 0.0
        && cfg.severe_flip_min_streak > 0
        && live_spread_apr <= cfg.severe_flip_exit_apr_pct
        && pos.severe_flip_streak >= cfg.severe_flip_min_streak
    {
        return ExitDecision::Exit("funding_flip_severe");
    }

    // P1-2 Top-of-hour funding harvest lock: within :50-:59 right before hourly funding settlement,
    // defer non-emergency soft exits when live funding is positive so we collect the imminent payout!
    if live_spread_apr > 0.0 && is_top_of_hour_funding_window(now_us_val) {
        return ExitDecision::Hold;
    }

    // 2. Basis windfall take-profit when funding has softened below 12% APR
    let gross_basis_mtm_bps = pos.entry_basis_bps + exit_basis_bps;
    let net_basis_pnl_bps = gross_basis_mtm_bps - pos.roundtrip_fee_bps;
    let est_cum_funding_bps = if pos.notional_usd > 1e-6 {
        pos.est_cum_funding_usd / pos.notional_usd * 1e4
    } else {
        0.0
    };
    let total_exit_net_bps = net_basis_pnl_bps + est_cum_funding_bps;
    if (net_basis_pnl_bps >= cfg.take_profit_basis_bps && live_spread_apr < 12.0)
        || (net_basis_pnl_bps >= cfg.take_profit_basis_bps * 1.6 && live_spread_apr < 25.0)
    {
        return ExitDecision::Exit("basis_take_profit");
    }

    // 2b. Low-APR profit harvest (`low_apr_take_profit`): when live funding has dried up (< stale_live_apr,
    //     default < 3% APR) for >= `low_apr_tp_min_streak` consecutive scans (default 6 = 30 min) AND unrealized
    //     basis MTM is positive (`gross_basis_mtm_bps > 0`), don't sit idle waiting for lagging 24h APR to decay
    //     while basis profit evaporates. Exits via patient Maker (`SoftClose`, never dual-Taker) if EITHER:
    //     - Path 1 (Net-basis profit lock): held >= `low_apr_tp_min_hold_hours` (4h), clean exit basis (>= -2bp),
    //       and both `net_basis_pnl_bps` and `total_exit_net_bps` >= `low_apr_tp_min_net_basis_bps` (+4bp); OR
    //     - Path 2 (Mature funding+basis harvest): held >= `low_apr_tp_harvest_min_hours` (12h), favorable exit
    //       basis (>= 0bp), and `total_exit_net_bps` >= `low_apr_tp_min_total_net_bps` (+8bp).
    let stale_live_apr = (cfg.exit_apr_pct * 0.5).min(3.0);
    if cfg.low_apr_tp_min_streak > 0
        && live_spread_apr < stale_live_apr
        && pos.stale_live_streak >= cfg.low_apr_tp_min_streak
        && gross_basis_mtm_bps > 0.0
    {
        let net_basis_lock = held_hours >= cfg.low_apr_tp_min_hold_hours
            && exit_basis_bps >= -2.0
            && net_basis_pnl_bps >= cfg.low_apr_tp_min_net_basis_bps
            && total_exit_net_bps >= cfg.low_apr_tp_min_net_basis_bps;
        let mature_profit_harvest = held_hours >= cfg.low_apr_tp_harvest_min_hours
            && exit_basis_bps >= 0.0
            && total_exit_net_bps >= cfg.low_apr_tp_min_total_net_bps;
        if net_basis_lock || mature_profit_harvest {
            return ExitDecision::Exit("low_apr_take_profit");
        }
    }

    // Structural positive entry-basis offset & long-stuck zombie relaxation:
    // If a position captured a wide structural positive basis at entry (e.g. ZRO +15.3bp, PUMP +24.1bp),
    // evaluating raw single-leg `exit_basis >= -4bp` falsely demands an extra +15..20bp windfall just to exit!
    let entry_credit = pos.entry_basis_bps.clamp(0.0, 20.0);
    let stale_zombie_relax_bps =
        if held_hours > 84.0 && live_spread_apr <= 1.5 && hist24_spread_apr <= 3.0 {
            ((held_hours - 84.0) / 24.0 * 3.0).clamp(0.0, 15.0)
        } else {
            0.0
        };

    // 3. Soft decay exit: respects minimum hold period (1.5x for high-fee >= 10bp RT pairs like
    //    hl-main<->arcus to prevent premature fee churn) AND refuses to lock in a net loss
    //    (< -2bp total_exit_net_bps) or dump into a hostile exit basis (< -4bp, unless strong >=10bp
    //    positive entry basis already keeps round-trip gross basis >= 0bp) while funding is
    //    NOT meaningfully inverted (>= -5% APR, capped at 72h so zombie capital is eventually freed).
    let eff_min_hold = if pos.roundtrip_fee_bps >= 10.0 {
        cfg.min_hold_hours * 1.5
    } else {
        cfg.min_hold_hours
    };
    let loss_guard_hours = (eff_min_hold * 1.5).max(72.0);
    if held_hours >= eff_min_hold
        && live_spread_apr < cfg.exit_apr_pct
        && hist24_spread_apr < cfg.exit_apr_pct
    {
        let hostile_exit =
            exit_basis_bps < -4.0 && !(pos.entry_basis_bps >= 10.0 && gross_basis_mtm_bps >= 0.0);
        // Even past `loss_guard_hours`, refuse to dump a non-inverted position into >6bp hostile exit basis
        // unless a >=10bp positive structural entry offset covers it (wait patiently for Maker convergence).
        let severe_soft_basis_block =
            live_spread_apr >= -5.0 && pos.entry_basis_bps < 10.0 && exit_basis_bps < -6.0;
        let loss_guard_block = live_spread_apr >= -5.0
            && (total_exit_net_bps < -2.0 || hostile_exit)
            && held_hours < loss_guard_hours;
        if !loss_guard_block && !severe_soft_basis_block {
            return ExitDecision::Exit("apr_decay");
        }
    }

    // 3b. Stale zero-APR escape: ONLY after >= 24h hold, when 24h history has also cooled (< 12%),
    //     live spread has stayed collapsed (< 3% APR) for >= 6 consecutive scans (30 min),
    //     exit basis is clean (>= -4bp) or round-trip net basis is near breakeven (>= -2bp),
    //     AND closing will NOT lock in a net loss (< -2bp total_exit_net_bps) while funding
    //     is still non-inverted (>= -5% APR, capped at loss_guard_hours so dead capital isn't trapped forever).
    let stale_live_hours = (cfg.min_hold_hours * 3.0).max(STALE_LIVE_MIN_HOURS);
    if held_hours >= stale_live_hours
        && live_spread_apr < stale_live_apr
        && hist24_spread_apr < STALE_LIVE_MAX_HIST24_APR
        && pos.stale_live_streak >= STALE_LIVE_REQUIRED_STREAK
        && (exit_basis_bps >= STALE_LIVE_MIN_EXIT_BASIS_BPS
            || net_basis_pnl_bps >= STALE_LIVE_MIN_NET_BASIS_BPS
            || (pos.entry_basis_bps >= 10.0 && gross_basis_mtm_bps >= 0.0))
    {
        let deep_loss_block =
            live_spread_apr >= -5.0 && total_exit_net_bps < -2.0 && held_hours < loss_guard_hours;
        if !deep_loss_block {
            return ExitDecision::Exit("apr_decay_live");
        }
    }

    // 3c. Long-stale zombie escape: frees dead zero-APR capital trapped by `loss_guard_block`
    //     (e.g. ZRO 0.0% APR for 39h+ with streak >= 72) instead of locking slots/margin indefinitely.
    //     For >= 48h zombies, accounts for positive structural `entry_credit` and gradual >84h
    //     opportunity-cost relaxation (3bp/day, max 15bp) so structural spread offsets can't trap a slot forever!
    let zombie_min_exit = if held_hours >= 48.0 {
        (-6.0 - entry_credit - stale_zombie_relax_bps).max(-30.0)
    } else {
        -6.0
    };
    if cfg.zombie_exit_min_streak > 0
        && held_hours >= cfg.zombie_exit_min_hours
        && live_spread_apr <= 1.5
        && hist24_spread_apr <= 2.0
        && pos.stale_live_streak >= cfg.zombie_exit_min_streak
        && exit_basis_bps >= zombie_min_exit
    {
        let has_strong_alt = best_alt
            .map(|a| a.score_apr_pct >= 30.0 && a.hist_apr_pct >= 25.0)
            .unwrap_or(false);
        if held_hours >= 36.0 || has_strong_alt {
            return ExitDecision::Exit("apr_decay_zombie");
        }
    }

    // 3d. Tiny dust stub cleanup (e.g. $28 CRWV partial-fill stub stuck for days occupying a full slot):
    //     Once held >= 24h and live APR cooled below entry bar, cleanly unwind tiny stubs (<50% of min_scaled)
    //     via patient Maker close to reclaim the full slot for $450+ candidates.
    let stub_cap = (cfg.min_scaled_notional_usd * 0.5).clamp(35.0, 60.0);
    if pos.notional_usd > 0.0
        && pos.notional_usd < stub_cap
        && held_hours >= 24.0
        && live_spread_apr < cfg.min_entry_apr_pct
        && (total_exit_net_bps >= -5.0 || held_hours >= 72.0)
    {
        return ExitDecision::Exit("dust_stub_cleanup");
    }

    // 4. Cost-aware smart rotation: rotate when slots OR shared margin pools are full, current position has
    //    decayed (< 10% effective APR; weights live heavily after >= 60m continuous collapse so lagging 24h avg
    //    doesn't lock dead 0%/negative positions!), closing is net-profitable (or cutting sustained <= -10% bleed),
    //    exit basis is clean (accounting for >=10bp structural positive entry basis), replacement has durable
    //    historical APR (>= 25%), AND switching cost pays back <= max_payback_hours.
    let rot_min_hold = cfg.min_hold_hours.max(16.0);
    if portfolio_full && held_hours >= rot_min_hold {
        let cur_eff_apr = if live_spread_apr < stale_live_apr && pos.stale_live_streak >= 12 {
            0.75 * live_spread_apr + 0.25 * hist24_spread_apr
        } else {
            live_spread_apr.max(hist24_spread_apr)
        };
        let rot_basis_ok = exit_basis_bps >= SMART_ROT_MIN_EXIT_BASIS_BPS
            || (pos.entry_basis_bps >= 10.0 && gross_basis_mtm_bps >= 0.0);
        let rot_net_ok = total_exit_net_bps > SMART_ROT_MIN_NET_PROFIT_BPS
            || (live_spread_apr <= -10.0 && pos.stale_live_streak >= 12 && total_exit_net_bps >= -3.0);
        if cur_eff_apr < SMART_ROT_MAX_CUR_APR && rot_basis_ok && rot_net_ok {
            if let Some(alt) = best_alt {
                let apr_gain = alt.score_apr_pct - cur_eff_apr;
                if apr_gain >= 35.0 && alt.hist_apr_pct >= 25.0 {
                    let eff_exit_basis = if pos.entry_basis_bps >= 10.0 {
                        (exit_basis_bps + entry_credit).min(exit_basis_bps.max(0.0))
                    } else {
                        exit_basis_bps
                    };
                    let exit_cost_bps = (0.5 * pos.roundtrip_fee_bps - eff_exit_basis).max(0.0);
                    let enter_cost_bps = (alt.roundtrip_fee_bps - alt.entry_basis_bps).max(0.0);
                    let switch_cost_bps = exit_cost_bps + enter_cost_bps;
                    let hourly_gain_bps = apr_gain * 100.0 / HOURS_PER_YEAR;
                    let rot_payback_h = if hourly_gain_bps > 1e-6 {
                        switch_cost_bps / hourly_gain_bps
                    } else {
                        9999.0
                    };
                    if rot_payback_h <= cfg.max_payback_hours {
                        return ExitDecision::Exit("smart_rotation");
                    }
                }
            }
        }
    }

    ExitDecision::Hold
}

/// Dynamic adverse entry-basis ceiling (bps):
/// - Defaults to `cfg.max_entry_adverse_basis_bps` (0.0bp) for ordinary pairs (`hist < 45%`),
///   deeply bleeding paying legs (`bleeding_leg_apr > cfg.bleeding_leg_warn_apr_pct`), or high-fee pairs (`> 10bp` RT).
/// - For clean, durable high-APR spreads (`hist >= 45%`, `fee <= 10bp`, non-bleeding):
///   - `hist >= 60%` OR (`has_idle_pool` with `free_margin >= 75%` AND `hist >= 45%`):
///     allows up to `cfg.idle_pool_max_adverse_basis_bps` (default `4.0bp`, i.e. `-4.0bp` basis).
///   - `hist >= 45%`: allows up to `cfg.high_apr_max_adverse_basis_bps` (default `3.5bp`, i.e. `-3.5bp` basis).
pub fn effective_max_entry_adverse_basis_bps_for_pool(
    cfg: &CarryStrategyConfig,
    roundtrip_fee_bps: f64,
    hist_apr_pct: f64,
    bleeding_leg_apr: f64,
    has_idle_pool: bool,
) -> f64 {
    let base = cfg.max_entry_adverse_basis_bps.max(0.0);
    let bleeding_warn = if cfg.bleeding_leg_warn_apr_pct > 0.0 {
        cfg.bleeding_leg_warn_apr_pct
    } else {
        40.0
    };
    // Never relax adverse entry basis for bleeding-leg pairs or high-fee (>10bp RT) pairs!
    if bleeding_leg_apr > bleeding_warn || roundtrip_fee_bps > MAX_DEFAULT_RT_FEE_BPS {
        return base;
    }
    if hist_apr_pct >= 60.0 || (has_idle_pool && hist_apr_pct >= 45.0) {
        return base
            .max(cfg.high_apr_max_adverse_basis_bps.max(0.0))
            .max(cfg.idle_pool_max_adverse_basis_bps.max(0.0));
    }
    if hist_apr_pct >= 45.0 {
        return base.max(cfg.high_apr_max_adverse_basis_bps.max(0.0));
    }
    base
}

/// Backward-compatible wrapper assuming non-bleeding leg and non-idle pool.
pub fn effective_max_entry_adverse_basis_bps(
    cfg: &CarryStrategyConfig,
    roundtrip_fee_bps: f64,
    hist_apr_pct: f64,
) -> f64 {
    effective_max_entry_adverse_basis_bps_for_pool(cfg, roundtrip_fee_bps, hist_apr_pct, 0.0, false)
}

/// Returns `true` when `(symbol, short_venue, long_venue)` has hit consecutive Maker open timeouts
/// (`>= maker_skip_cooldown_streak`) within the last `maker_skip_cooldown_secs`.
pub fn is_maker_skip_cooled_down(
    streak: u32,
    last_skip_ts_us: i64,
    now_us_val: i64,
    cfg: &CarryStrategyConfig,
) -> bool {
    if cfg.maker_skip_cooldown_streak == 0 || cfg.maker_skip_cooldown_secs == 0 {
        return false;
    }
    if streak < cfg.maker_skip_cooldown_streak {
        return false;
    }
    let elapsed_secs = (now_us_val - last_skip_ts_us).max(0) as u64 / 1_000_000;
    elapsed_secs < cfg.maker_skip_cooldown_secs
}

/// Pure gate for Carry Delta-Heal: requires 90s post-trade grace (covers top-ups & prior heals!),
/// no active Maker execution on this symbol, and fresh REST reconciles on BOTH legs after the trade.
pub fn should_allow_delta_heal(
    now_us_val: i64,
    last_trade_ts_us: i64,
    short_last_sync_us: i64,
    long_last_sync_us: i64,
    maker_busy: bool,
) -> bool {
    if maker_busy {
        return false;
    }
    if now_us_val - last_trade_ts_us < 90_000_000 {
        return false;
    }
    let min_sync_ts = last_trade_ts_us + 5_000_000;
    short_last_sync_us > min_sync_ts && long_last_sync_us > min_sync_ts
}

/// Soft-close L2 sweep impact cap (bps vs BBO) on the Taker hedge leg.
/// Non-emergency soft closes (`apr_decay`, `apr_decay_live`, `apr_decay_zombie`, `smart_rotation`,
/// `basis_take_profit`) defer when the hedge leg's book is temporarily too thin; emergency exits
/// (`funding_flip`, `funding_flip_severe`, `liq_distance_guard`, etc.) always bypass this gate.
pub const SOFT_CLOSE_MAX_HEDGE_IMPACT_BPS: f64 = 4.0;

/// Returns `true` when a non-emergency soft close should defer because the Taker hedge leg's
/// live L2 sweep impact exceeds `SOFT_CLOSE_MAX_HEDGE_IMPACT_BPS` (4.0bp).
pub fn should_defer_soft_close_thin_book(reason: &str, hedge_impact_bps: f64) -> bool {
    !is_emergency_exit_reason(reason)
        && (!hedge_impact_bps.is_finite() || hedge_impact_bps > SOFT_CLOSE_MAX_HEDGE_IMPACT_BPS)
}

/// Profit- and staleness-aware thin-book close gate:
/// - `basis_take_profit` whose L2-VWAP-adjusted `net_basis_pnl_bps` STILL clears `take_profit_basis_bps`
///   allows up to `12.0bp` L2 impact (prevents KIOXIA +33bp TP from being blocked 431x by a 5.9bp book!).
/// - `low_apr_take_profit` with `>= +4bp` net basis allows up to `8.0bp`.
/// - `dust_stub_cleanup` allows up to `10.0bp`; `apr_decay_zombie` and `>= 96h` decayed zombies allow `8.0bp`.
/// - Ordinary soft exits remain strictly capped at `SOFT_CLOSE_MAX_HEDGE_IMPACT_BPS` (`4.0bp`).
pub fn should_defer_soft_close_thin_book_with_edge(
    reason: &str,
    hedge_impact_bps: f64,
    net_basis_pnl_bps: f64,
    take_profit_basis_bps: f64,
    held_hours: f64,
) -> bool {
    if is_emergency_exit_reason(reason) {
        return false;
    }
    if !hedge_impact_bps.is_finite() {
        return true;
    }
    let max_imp = match reason {
        "basis_take_profit" if net_basis_pnl_bps >= take_profit_basis_bps => 12.0,
        "basis_convergence_tp" => 12.0,
        "low_apr_take_profit" if net_basis_pnl_bps >= 4.0 => 8.0,
        "dust_stub_cleanup" => 10.0,
        "apr_decay_zombie" => 8.0,
        "apr_decay" | "apr_decay_live" if held_hours >= 96.0 => 8.0,
        _ => SOFT_CLOSE_MAX_HEDGE_IMPACT_BPS,
    };
    hedge_impact_bps > max_imp
}

/// Returns `true` when a partial Maker fill is still too small to hedge immediately
/// (e.g. below Leg 2's `min_notional` on opens, or a dust sliver on a larger close)
/// so the resting order should stay alive to accumulate more fills before deadline.
/// Once this returns `false`, `execute_maker_leg` returns in 0ms and cancels any remainder
/// asynchronously in parallel with Leg 2 Taker hedging.
pub fn should_keep_resting_on_partial_fill(
    total_filled: f64,
    target_qty: f64,
    filled_usd: f64,
    min_hedge_notional_usd: f64,
) -> bool {
    min_hedge_notional_usd > 0.0
        && total_filled < target_qty * 0.995
        && filled_usd < min_hedge_notional_usd
}

/// Maximum grace (ms) after first tiny dust fill on a BRAND-NEW OPEN before hedging immediately.
/// Keeps closes strictly 0ms (`open_dust_floor_usd == 0.0`), while giving multi-child fills on
/// brand-new opens up to 2.0s to grow past tiny dust (e.g. $24 -> >=$60) with Binance toxic-pull
/// and basis anti-snipe guards remaining 100% active every 50ms.
pub const OPEN_DUST_PARTIAL_GRACE_MS: u64 = 2_000;

/// Compute the brief open-dust partial-fill floor (USD) without ever panicking when `min_hedge_notional_usd > 60.0`
/// (e.g. Bulk venues with `$50` min notional => `$62.5` `min_hedge_notional_usd`).
#[inline]
pub fn calc_open_dust_floor_usd(reduce_only: bool, order_usd: f64, min_hedge_notional_usd: f64) -> f64 {
    if reduce_only {
        0.0
    } else {
        (order_usd * 0.15).min(60.0).max(min_hedge_notional_usd)
    }
}

pub fn should_keep_resting_partial_with_open_grace(
    total_filled: f64,
    target_qty: f64,
    filled_usd: f64,
    min_hedge_notional_usd: f64,
    open_dust_floor_usd: f64,
    since_first_fill_ms: u64,
) -> bool {
    if total_filled >= target_qty * 0.995 {
        return false;
    }
    if should_keep_resting_on_partial_fill(total_filled, target_qty, filled_usd, min_hedge_notional_usd) {
        return true;
    }
    open_dust_floor_usd > min_hedge_notional_usd
        && filled_usd < open_dust_floor_usd
        && since_first_fill_ms < OPEN_DUST_PARTIAL_GRACE_MS
}

/// Toxic-flow hedge-jump anti-snipe abort threshold (bps vs placement anchor).
pub const ANTI_SNIPE_DRIFT_BPS: f64 = 2.5;

/// Basis / anti-snipe guard mode for `execute_maker_leg` (protects BOTH opens and soft-exit closes!).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MakerBasisGuard {
    /// Opening Carry: enforce `basis >= min_entry_basis_bps - extra_buf` AND `< 2.5bp` drift vs anchor,
    /// and aim passive Maker quotes at `target_entry_basis_bps` (never worse than `min_entry_basis_bps`).
    Open {
        min_entry_basis_bps: f64,
        target_entry_basis_bps: f64,
    },
    /// Soft-exit Close (`apr_decay`, `apr_decay_live`, `apr_decay_zombie`, `smart_rotation`, `basis_take_profit`, `low_apr_take_profit`):
    /// enforce `close_basis >= min_close_basis_bps - extra_buf` AND `< 2.5bp` drift vs anchor,
    /// and aim passive Maker quotes at `target_close_basis_bps` (within 3.5bp behind BBO) before
    /// falling back to `min_close_basis_bps` (within 6.0bp behind BBO).
    SoftClose {
        min_close_basis_bps: f64,
        target_close_basis_bps: f64,
    },
    /// Emergency / Flip exit: no basis floor.
    Unrestricted,
}

/// Target close basis (bps) for passive Maker quotes during `SoftClose`:
/// actively steps up to +3.0bp better than `min_close_basis_bps` (capped at 0.0bp when floor is negative)
/// so soft exits seek near-zero / less-negative close basis instead of settling at the worst floor.
pub fn soft_close_target_basis_bps(min_close_basis_bps: f64) -> f64 {
    if min_close_basis_bps >= 0.0 {
        min_close_basis_bps
    } else {
        (min_close_basis_bps + 3.0).min(0.0).max(min_close_basis_bps)
    }
}

/// Pure basis + 2.5bp anti-snipe check shared by Carry opens and soft-exit closes.
pub fn maker_basis_guard_ok(
    guard: MakerBasisGuard,
    _cfg: &CarryStrategyConfig,
    basis_bps: f64,
    extra_buf_bps: f64,
    anchor_basis: Option<f64>,
) -> bool {
    if !basis_bps.is_finite() {
        return false;
    }
    match guard {
        MakerBasisGuard::Unrestricted => true,
        MakerBasisGuard::Open {
            min_entry_basis_bps,
            ..
        } => {
            if basis_bps < min_entry_basis_bps - extra_buf_bps {
                return false;
            }
            if let Some(anc) = anchor_basis {
                if anc - basis_bps >= ANTI_SNIPE_DRIFT_BPS {
                    return false;
                }
            }
            true
        }
        MakerBasisGuard::SoftClose {
            min_close_basis_bps,
            ..
        } => {
            if basis_bps < min_close_basis_bps - extra_buf_bps {
                return false;
            }
            if let Some(anc) = anchor_basis {
                if anc - basis_bps >= ANTI_SNIPE_DRIFT_BPS {
                    return false;
                }
            }
            true
        }
    }
}

/// Basis-targeted passive Maker quote price: starts from passive BBO (`calc_passive_maker_px`, which never crosses)
/// and steps deeper passively whenever needed to lock in:
/// - For `Open`: `target_entry_basis_bps` (within 3.5bp behind BBO), else `min_entry_basis_bps` (within 6.0bp behind BBO);
/// - For `SoftClose`: `target_close_basis_bps` (within 3.5bp behind BBO), else `min_close_basis_bps` (within 6.0bp behind BBO).
/// Returns `None` if even the minimum basis would sit > 6.0bp behind BBO (avoiding a hopeless 55s wait).
#[allow(clippy::too_many_arguments)]
pub fn calc_basis_targeted_maker_px(
    v1: VenueId,
    side1: Side,
    bbo1: &BboSnapshot,
    spec1: &InstrumentSpec,
    v2: VenueId,
    side2: Side,
    b2_book: &OrderBook,
    qty: f64,
    guard: MakerBasisGuard,
    usdt_fx: f64,
) -> Option<f64> {
    let passive_px = calc_passive_maker_px(side1, bbo1, spec1);
    if passive_px <= 0.0 || !passive_px.is_finite() {
        return None;
    }
    let (min_basis_bps, target_basis_bps) = match guard {
        MakerBasisGuard::Unrestricted => return Some(passive_px),
        MakerBasisGuard::Open {
            min_entry_basis_bps,
            target_entry_basis_bps,
        } => (min_entry_basis_bps, Some(target_entry_basis_bps)),
        MakerBasisGuard::SoftClose {
            min_close_basis_bps,
            target_close_basis_bps,
        } => (min_close_basis_bps, Some(target_close_basis_bps)),
    };
    let bbo2 = b2_book.bbo()?;
    let est_ntl = qty * passive_px;
    let hedge_px_raw = b2_book
        .estimate_taker_vwap(side2, est_ntl)
        .map(|(vwap, _)| vwap)
        .unwrap_or_else(|| match side2 {
            Side::Buy => bbo2.ask_px,
            Side::Sell => bbo2.bid_px,
        });
    let hedge_usd = venue_price_to_usd(v2, hedge_px_raw, usdt_fx);
    if hedge_usd <= 0.0 || !hedge_usd.is_finite() {
        return Some(passive_px);
    }

    let usd_to_v1 = |px_usd: f64| -> f64 {
        if v1 == VenueId::PopDex && usdt_fx.is_finite() && (0.90..=1.10).contains(&usdt_fx) {
            px_usd / usdt_fx
        } else {
            px_usd
        }
    };
    let price_for_basis = |desired_bps: f64| -> f64 {
        match side1 {
            // Sell Maker (open short OR close long): s_usd >= l_usd * (1 + bps/1e4) -> round UP (more passive)
            Side::Sell => {
                let req_raw = usd_to_v1(hedge_usd * (1.0 + desired_bps / 1e4));
                passive_px.max(spec1.round_price(req_raw, true))
            }
            // Buy Maker (open long OR close short): l_usd <= s_usd / (1 + bps/1e4) -> round DOWN (more passive)
            Side::Buy => {
                let req_raw = usd_to_v1(hedge_usd / (1.0 + desired_bps / 1e4));
                passive_px.min(spec1.round_price(req_raw, false))
            }
        }
    };
    let behind_bbo_bps = |px: f64| -> f64 {
        match side1 {
            Side::Sell => ((px / passive_px) - 1.0).max(0.0) * 1e4,
            Side::Buy => (1.0 - (px / passive_px)).max(0.0) * 1e4,
        }
    };

    if let Some(target_bps) = target_basis_bps {
        // Opening: aim for target (+1bp) if within 3.5bp behind BBO; else fall back to min floor if within 6.0bp.
        let target_px = price_for_basis(target_bps.max(min_basis_bps));
        if behind_bbo_bps(target_px) <= 3.5 {
            return Some(target_px);
        }
    }
    let floor_px = price_for_basis(min_basis_bps);
    if behind_bbo_bps(floor_px) <= 6.0 {
        return Some(floor_px);
    }
    None
}

/// Returns `true` when a non-liquidation Taker-only close (where neither leg supports Maker)
/// should defer because the live Taker-Taker exit basis is worse than `min_close_basis_bps`.
pub fn should_defer_taker_close_wide_basis(
    reason: &str,
    live_exit_basis_bps: f64,
    min_close_basis_bps: f64,
) -> bool {
    !is_emergency_exit_reason(reason)
        && (!live_exit_basis_bps.is_finite() || live_exit_basis_bps < min_close_basis_bps)
}

/// Pure accounting summary for full & partial carry position closes.
#[derive(Debug, Clone)]
pub struct CloseAccountingOutcome {
    pub matched_legs: bool,
    pub closed_matched: f64,
    pub pos_closed_frac: f64,
    pub realized_funding_usd: f64,
    pub pos_rem_qty: f64,
    pub order_unmatched_qty: f64,
    pub rem_notional_usd: f64,
    pub keep_position: bool,
    pub outcome: CloseOutcome,
}

/// Separate full position inventory (`initial_pos_qty`) from order slice (`order_qty`), compute
/// proportional accrued funding realization, and decide whether remaining inventory stays tracked.
#[allow(clippy::too_many_arguments)]
pub fn compute_close_accounting(
    short_venue: VenueId,
    long_venue: VenueId,
    initial_pos_qty: f64,
    order_qty: f64,
    filled1: f64,
    total_filled2: f64,
    short_first: bool,
    est_cum_funding_usd: f64,
    mid_close_usd: f64,
    min_track_qty: f64,
) -> CloseAccountingOutcome {
    let closed_matched = filled1.min(total_filled2).max(0.0);
    let tolerance = order_qty.abs().max(1.0) * 1e-12;
    let matched_legs = closed_matched > 0.0 && (filled1 - total_filled2).abs() <= tolerance;
    let init_q = initial_pos_qty.max(1e-12);
    let pos_closed_frac = (closed_matched / init_q).clamp(0.0, 1.0);
    let realized_funding_usd = est_cum_funding_usd * pos_closed_frac;
    let pos_rem_qty = (initial_pos_qty - closed_matched).max(0.0);
    let order_unmatched_qty = (order_qty - closed_matched).max(0.0);
    let rem_notional_usd = pos_rem_qty * mid_close_usd;
    let keep_position = (pos_rem_qty > min_track_qty && rem_notional_usd >= 15.0)
        || (!matched_legs && (filled1 - total_filled2).abs() > min_track_qty);

    let (s_filled, l_filled) = if short_first {
        (filled1, total_filled2)
    } else {
        (total_filled2, filled1)
    };
    let outcome = if !matched_legs {
        let short_remaining_qty = (initial_pos_qty - s_filled).max(0.0);
        let long_remaining_qty = (initial_pos_qty - l_filled).max(0.0);
        let net_imbalance_signed = long_remaining_qty - short_remaining_qty;
        let (repair_venue, repair_side, repair_qty) = if net_imbalance_signed >= 0.0 {
            (long_venue, Side::Sell, net_imbalance_signed)
        } else {
            (short_venue, Side::Buy, -net_imbalance_signed)
        };
        CloseOutcome::NeedsReconcile {
            matched_qty: closed_matched,
            order_unmatched_qty,
            short_remaining_qty,
            long_remaining_qty,
            net_imbalance_signed,
            repair_venue,
            repair_side,
            repair_qty,
        }
    } else if !keep_position {
        CloseOutcome::FullyClosed {
            matched_qty: closed_matched,
        }
    } else {
        CloseOutcome::PartiallyReduced {
            matched_qty: closed_matched,
            order_unmatched_qty,
            position_remaining_qty: pos_rem_qty,
            dust_remaining: pos_rem_qty > 1e-12
                && (pos_rem_qty <= min_track_qty || rem_notional_usd < 15.0),
        }
    };

    CloseAccountingOutcome {
        matched_legs,
        closed_matched,
        pos_closed_frac,
        realized_funding_usd,
        pos_rem_qty,
        order_unmatched_qty,
        rem_notional_usd,
        keep_position,
        outcome,
    }
}

/// Apply close accounting to `active_positions`. Returns `true` when removed (slot freed),
/// or `false` when remaining inventory stays tracked with scaled funding and bumped `version`.
pub fn apply_close_accounting_to_state(
    active_positions: &mut Vec<CarryPosition>,
    pos: &CarryPosition,
    initial_pos_qty: f64,
    acct: &CloseAccountingOutcome,
    now_us_val: i64,
) -> bool {
    let matches_pos = |p: &CarryPosition| -> bool {
        (!pos.position_id.is_empty() && p.position_id == pos.position_id)
            || (p.symbol == pos.symbol
                && p.short_venue == pos.short_venue
                && p.long_venue == pos.long_venue)
    };
    if acct.keep_position {
        if let Some(p) = active_positions.iter_mut().find(|p| matches_pos(p)) {
            let rem_frac = (acct.pos_rem_qty / initial_pos_qty.max(1e-12)).clamp(0.0, 1.0);
            p.qty = acct.pos_rem_qty;
            p.notional_usd = acct.rem_notional_usd;
            p.est_cum_funding_usd *= rem_frac;
            p.version = p.version.saturating_add(1);
            p.last_trade_ts_us = now_us_val;
        }
        false
    } else {
        active_positions.retain(|p| !matches_pos(p));
        true
    }
}

/// Minimum acceptable close basis (bps) during patient non-liquidation closes so resting Maker
/// orders (or Taker-only pairs) wait for basis convergence instead of giving back accrued funding.
pub fn soft_close_min_basis_bps(
    cfg: &CarryStrategyConfig,
    pos: &CarryPosition,
    reason: &str,
    held_hours: f64,
    est_cum_funding_bps: f64,
) -> f64 {
    let entry_credit = pos.entry_basis_bps.clamp(0.0, 20.0);
    let relax_start_hours = (cfg.min_hold_hours * 1.5).max(84.0);
    let stale_zombie_relax =
        if held_hours > relax_start_hours
            && pos.last_live_apr_pct <= 1.5
            && pos.last_hist24_apr_pct <= 3.0
        {
            ((held_hours - relax_start_hours) / 24.0 * 3.0).clamp(0.0, 15.0)
        } else {
            0.0
        };

    if reason == "basis_take_profit" {
        return (cfg.take_profit_basis_bps - 3.0) + pos.roundtrip_fee_bps - pos.entry_basis_bps;
    }
    if reason == "basis_convergence_tp" {
        let min_keep_net = (cfg.basis.live_exit_min_threshold_bps - 2.0).max(3.0);
        return min_keep_net + pos.roundtrip_fee_bps - pos.entry_basis_bps;
    }
    if reason == "low_apr_take_profit" {
        // Keep the exit strictly net-profitable and protect positive unrealized basis MTM (with 2–2.5bp
        // execution hysteresis so normal BBO jitter doesn't abort passive Maker fills).
        let min_keep_net = (cfg.low_apr_tp_min_net_basis_bps - 2.0).max(1.0);
        let profit_floor =
            min_keep_net + pos.roundtrip_fee_bps - pos.entry_basis_bps - est_cum_funding_bps;
        let mtm_floor = -pos.entry_basis_bps - 2.5;
        return profit_floor.max(mtm_floor).max(-2.5);
    }
    if reason == "dust_stub_cleanup" {
        return (-6.0 - entry_credit).max(-20.0);
    }
    if reason == "smart_rotation" {
        let breakeven_basis = pos.roundtrip_fee_bps - pos.entry_basis_bps - est_cum_funding_bps;
        let struct_floor = if pos.entry_basis_bps >= 10.0 {
            (SMART_ROT_MIN_EXIT_BASIS_BPS - 1.0 - entry_credit).max(-25.0)
        } else {
            SMART_ROT_MIN_EXIT_BASIS_BPS - 1.0
        };
        return breakeven_basis.max(struct_floor);
    }
    // Funding flips are NOT liquidation emergencies: paying 0.1–0.6 bp/hr while waiting for basis
    // convergence beats dumping at -15..-30bp! Scale floor gently with negative bleed severity
    // while crediting 75% of any positive structural entry basis so inverted positions don't stall:
    if matches!(reason, "funding_flip" | "funding_flip_severe") {
        let base = if pos.last_live_apr_pct > -25.0 {
            -2.5
        } else if pos.last_live_apr_pct > -60.0 {
            -4.5
        } else {
            -7.0
        };
        return (base - 0.75 * entry_credit).max(-25.0);
    }
    // Zero-APR zombie costs ~0bp/hr initially -> never dump wider than -5bp before 48h;
    // after >=48h credit positive structural entry basis & gradual >84h opportunity-cost relaxation
    // so structural cross-venue spread offsets (e.g. ZRO +15.3bp entry / -24.7bp exit) never lock a slot forever!
    if reason == "apr_decay_zombie" {
        let extra = if held_hours >= 48.0 {
            entry_credit + stale_zombie_relax
        } else {
            0.0
        };
        return (-5.0 - extra).max(-30.0);
    }
    // apr_decay / apr_decay_live patient stepped floor by bleeding severity:
    // - Non-inverted (>= -5% APR) & < 72h: net exit >= -2bp, floor capped at -2.0bp (or -2 - entry_credit for >=10bp structural entry);
    // - Non-inverted (>= -5% APR) & >= 72h: -4.0bp minus positive entry credit & >84h zombie relaxation (capped at -30bp);
    // - Mildly negative (-15% <= APR < -5%): -3.0bp (minus 75% positive entry credit);
    // - Moderately negative (-30% < APR < -15%): -5.0bp (minus 75% positive entry credit);
    // - Deeply negative (<= -30% APR): -7.0bp (minus 75% positive entry credit).
    if pos.last_live_apr_pct >= -5.0 {
        let tight_guard_hours = (cfg.min_hold_hours * 1.5).max(72.0);
        if held_hours < tight_guard_hours {
            let net_floor_basis =
                -2.0 + pos.roundtrip_fee_bps - pos.entry_basis_bps - est_cum_funding_bps;
            let struct_floor = if pos.entry_basis_bps >= 10.0 {
                (-2.0 - entry_credit).max(-25.0)
            } else {
                -2.0
            };
            net_floor_basis.max(struct_floor)
        } else if pos.entry_basis_bps >= 10.0 {
            (-4.0 - entry_credit - stale_zombie_relax).max(-30.0)
        } else {
            // Non-inverted soft exit without structural >=10bp entry offset: preserve -4.0bp base
            // and never relax past -6.0bp on stale hours (wait patiently for Maker convergence).
            (-4.0 - entry_credit).max(-6.0)
        }
    } else if pos.last_live_apr_pct >= -15.0 {
        (-3.0 - 0.75 * entry_credit).max(-25.0)
    } else if pos.last_live_apr_pct > -30.0 {
        (-5.0 - 0.75 * entry_credit).max(-25.0)
    } else {
        (-7.0 - 0.75 * entry_credit).max(-25.0)
    }
}

/// Realistic exit basis (bps) when closing with passive Maker on one leg + L2-VWAP Taker hedge on the other.
/// Caps Maker spread-capture credit at 12.5bp vs mid so ultra-wide illiquid quotes never fabricate phantom TP.
#[allow(clippy::too_many_arguments)]
pub fn calc_maker_assisted_exit_basis_bps(
    short_venue: VenueId,
    long_venue: VenueId,
    s_book: &OrderBook,
    l_book: &OrderBook,
    spec_s: Option<&InstrumentSpec>,
    spec_l: Option<&InstrumentSpec>,
    notional_usd: f64,
    maker_choice: Option<bool>,
    usdt_usd_rate: f64,
) -> Option<f64> {
    let sbbo = s_book.bbo()?;
    let lbbo = l_book.bbo()?;
    if sbbo.ask_px <= 0.0 || lbbo.bid_px <= 0.0 {
        return None;
    }
    let max_maker_improve = 12.5 / 1e4;
    let (s_raw, l_raw) = match (maker_choice, spec_s, spec_l) {
        (Some(true), Some(ss), _) => {
            // Buy back short passively on short_venue, sell long via Taker L2-VWAP on long_venue
            let m_px = calc_passive_maker_px(Side::Buy, &sbbo, ss)
                .max(sbbo.mid * (1.0 - max_maker_improve));
            let t_px = l_book
                .estimate_taker_vwap(Side::Sell, notional_usd)
                .map(|(v, _)| v)
                .unwrap_or(lbbo.bid_px);
            (m_px, t_px)
        }
        (Some(false), _, Some(ls)) => {
            // Sell long passively on long_venue, buy back short via Taker L2-VWAP on short_venue
            let m_px = calc_passive_maker_px(Side::Sell, &lbbo, ls)
                .min(lbbo.mid * (1.0 + max_maker_improve));
            let t_px = s_book
                .estimate_taker_vwap(Side::Buy, notional_usd)
                .map(|(v, _)| v)
                .unwrap_or(sbbo.ask_px);
            (t_px, m_px)
        }
        _ => {
            let s_t = s_book
                .estimate_taker_vwap(Side::Buy, notional_usd)
                .map(|(v, _)| v)
                .unwrap_or(sbbo.ask_px);
            let l_t = l_book
                .estimate_taker_vwap(Side::Sell, notional_usd)
                .map(|(v, _)| v)
                .unwrap_or(lbbo.bid_px);
            (s_t, l_t)
        }
    };
    let s_usd = venue_price_to_usd(short_venue, s_raw, usdt_usd_rate);
    let l_usd = venue_price_to_usd(long_venue, l_raw, usdt_usd_rate);
    if s_usd <= 0.0 || l_usd <= 0.0 {
        return None;
    }
    Some((l_usd / s_usd - 1.0) * 1e4)
}

/// Choose leg execution order for Carry opens & closes:
/// 1. Execute `EntropyIo` (`hl:io`, ~800ms HIP-3 taker) FIRST so we never sit unhedged waiting on it;
/// 2. Otherwise execute the non-Lighter leg FIRST (deterministic 6-90ms fill before 0bp Lighter leg).
pub fn prefer_short_leg_first(short_venue: VenueId, long_venue: VenueId) -> bool {
    if short_venue == VenueId::EntropyIo {
        true
    } else if long_venue == VenueId::EntropyIo {
        false
    } else {
        !matches!(short_venue, VenueId::LighterRh | VenueId::LighterMain)
    }
}

/// Compute exact common base quantity compatible with BOTH venues' step sizes & min bounds.
pub fn compute_common_qty(
    notional_usd: f64,
    ref_px: f64,
    spec_a: &InstrumentSpec,
    spec_b: &InstrumentSpec,
) -> Option<f64> {
    if notional_usd <= 0.0 || ref_px <= 0.0 {
        return None;
    }
    let step_a = if spec_a.step_size > 0.0 {
        spec_a.step_size
    } else {
        10f64.powi(-(spec_a.size_decimals as i32))
    };
    let step_b = if spec_b.step_size > 0.0 {
        spec_b.step_size
    } else {
        10f64.powi(-(spec_b.size_decimals as i32))
    };
    let coarse = step_a.max(step_b);
    if coarse <= 0.0 {
        return None;
    }
    let raw = notional_usd / ref_px;
    let lots = (raw / coarse + 1e-9).floor();
    let dec = spec_a.size_decimals.min(spec_b.size_decimals).min(8) as i32;
    let f = 10f64.powi(dec);
    let qty = ((lots * coarse) * f).round() / f;
    let min_b = spec_a.min_base.max(spec_b.min_base);
    let min_n = spec_a.min_notional.max(spec_b.min_notional).max(11.0);
    if qty < min_b || qty * ref_px < min_n {
        None
    } else {
        Some(qty)
    }
}

/// Tracks an in-flight passive Carry Maker ALO order so `ArbEngine::handle_private_event`
/// delivers fills in 0ms directly to Carry (never double-hedged by Mode B, never pruned by orphan audit).
struct ActiveCarryMaker {
    venue: VenueId,
    symbol: String,
    side: Side,
    cloid: String,
    order_id: Option<String>,
    fill_tx: mpsc::UnboundedSender<FillEvent>,
    status_tx: watch::Sender<Option<OrderStatus>>,
}

/// Result of `execute_maker_leg`. On a hedgeable partial fill, returns in 0ms while cancelling the
/// resting remainder concurrently via `late_fill_handle`, which resolves to any extra `(qty, notional)`
/// filled during the brief cancel-in-flight window and clears `active_maker` once drained.
struct MakerFillResult {
    filled_qty: f64,
    avg_px: f64,
    last_fill_ts: i64,
    late_fill_handle: Option<tokio::task::JoinHandle<(f64, f64)>>,
}

/// Spawn a parallel cancel + short drain for a partially filled Maker order so Leg 2 Taker hedging
/// fires with 0ms delay while any cancel-race extra fills are still captured and caught up cleanly.
fn spawn_parallel_maker_cancel(
    active_maker: Arc<Mutex<Option<ActiveCarryMaker>>>,
    adp1: Arc<dyn ExchangeAdapter>,
    symbol: String,
    oid: String,
    cloid: String,
    mut fill_rx: mpsc::UnboundedReceiver<FillEvent>,
    mut seen_tids: HashSet<String>,
) -> tokio::task::JoinHandle<(f64, f64)> {
    tokio::spawn(async move {
        let _ = adp1.cancel_order(&symbol, &oid, &cloid).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut extra_qty = 0.0f64;
        let mut extra_ntl = 0.0f64;
        while let Ok(f) = fill_rx.try_recv() {
            if !f.trade_id.is_empty() && !seen_tids.insert(f.trade_id.clone()) {
                continue;
            }
            if f.qty_delta > 1e-12 && f.price > 0.0 {
                extra_qty += f.qty_delta;
                extra_ntl += f.qty_delta * f.price;
            }
        }
        let mut g = active_maker.lock();
        if g.as_ref().map(|s| s.cloid.as_str()) == Some(cloid.as_str()) {
            g.take();
        }
        (extra_qty, extra_ntl)
    })
}

/// Mode A — 24/7 Cross-Venue Funding-Rate + Basis Carry Allocator.
pub struct FundingCarryEngine {
    cfg: CarryStrategyConfig,
    book_stale_ms: i64,
    boot_ts_us: i64,
    shadow_mode: bool,
    state_path: String,
    arcus_history_path: String,
    bulk_history_path: String,
    ondo_history_path: String,
    candidate_symbols: HashSet<String>,
    equity_symbols: HashSet<String>,
    excluded_symbols: HashSet<String>,
    mode_b_symbols: HashSet<String>,
    excluded_venue_symbols: HashMap<VenueId, HashSet<String>>,
    http: Client,
    books: SharedBooks,
    specs: SharedSpecs,
    adapters: HashMap<VenueId, Arc<dyn ExchangeAdapter>>,
    risk: Arc<Mutex<RiskManager>>,
    telemetry: Arc<Telemetry>,
    state: Arc<Mutex<CarryStateFile>>,
    hist_cache: Mutex<HashMap<(VenueId, String), HistCacheEntry>>,
    usdt_usd_rate: Mutex<f64>,
    usdt_usd_rate_ts_us: Mutex<i64>,
    cloid_seq: AtomicU64,
    active_maker: Arc<Mutex<Option<ActiveCarryMaker>>>,
    mismatch_streaks: Mutex<HashMap<String, (bool, u32)>>,
    naked_orphan_streaks: Mutex<HashMap<String, (VenueId, bool, u32)>>,
    maker_open_skip_streaks: Mutex<HashMap<(String, VenueId, VenueId), (u32, i64)>>,
    // One complete action (including hedge / cancel) at a time. Funding reads,
    // entry spacing, and 15s emergency detection never hold this lock.
    action: tokio::sync::Mutex<()>,
    // Raised by independent 15s emergency detector so resting routine Maker orders
    // cancel, confirm & hedge any late fills, and release `action` immediately.
    emergency_preempt: AtomicBool,
    // Optional non-order-placing Mode A basis observation & cashflow ledger sidecar (`[carry.basis]`).
    basis_observer: Option<Arc<BasisObserver>>,
    shutdown_rx: Mutex<Option<watch::Receiver<bool>>>,
}

const CARRY_MAKER_MAX_LEADER_REQUOTES: u32 = 8;
const CARRY_MAKER_FAST_CHASE_MIN_AGE_MS: u64 = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LeaderMakerAction {
    Hold,
    ToxicPull,
    FastChase,
}

/// Pure Binance Futures leader guard for a resting Carry Maker ALO order.
/// Returns `(action, signed_adverse_bps)` where positive `signed_adverse_bps` means Binance moved
/// AGAINST our resting Maker side (Buy threatened by drop; Sell threatened by rally).
/// Note: `ToxicPull` ALWAYS fires even when `remaining_requotes == 0` (protecting capital first;
/// caller simply skips re-posting once requote budget is spent).
fn eval_carry_maker_leader_action(
    side: Side,
    anchor_mid: f64,
    live_mid: f64,
    elapsed_ms: u64,
    toxic_pull_bps: f64,
    chase_bps: f64,
    remaining_requotes: u32,
) -> (LeaderMakerAction, f64) {
    if anchor_mid <= 0.0 || live_mid <= 0.0 || !anchor_mid.is_finite() || !live_mid.is_finite() {
        return (LeaderMakerAction::Hold, 0.0);
    }
    let adverse_bps = match side {
        Side::Buy => (anchor_mid - live_mid) / anchor_mid * 1e4,
        Side::Sell => (live_mid - anchor_mid) / anchor_mid * 1e4,
    };
    if toxic_pull_bps > 0.0 && adverse_bps >= toxic_pull_bps {
        return (LeaderMakerAction::ToxicPull, adverse_bps);
    }
    if chase_bps > 0.0
        && remaining_requotes > 0
        && elapsed_ms >= CARRY_MAKER_FAST_CHASE_MIN_AGE_MS
        && (-adverse_bps) >= chase_bps
    {
        return (LeaderMakerAction::FastChase, adverse_bps);
    }
    (LeaderMakerAction::Hold, adverse_bps)
}

impl FundingCarryEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: CarryStrategyConfig,
        book_stale_ms: i64,
        shadow_mode: bool,
        log_dir: &str,
        excluded_symbols: HashSet<String>,
        mode_b_symbols: HashSet<String>,
        excluded_venue_symbols: HashMap<VenueId, HashSet<String>>,
        books: SharedBooks,
        specs: SharedSpecs,
        adapters: HashMap<VenueId, Arc<dyn ExchangeAdapter>>,
        risk: Arc<Mutex<RiskManager>>,
        telemetry: Arc<Telemetry>,
    ) -> Arc<Self> {
        let state_path = format!("{}/carry_state.json", log_dir);
        let arcus_history_path = format!("{}/arcus_funding_history.json", log_dir);
        let bulk_history_path = format!("{}/bulk_funding_history.json", log_dir);
        let ondo_history_path = format!("{}/ondo_funding_history.json", log_dir);
        let candidate_symbols: HashSet<String> = cfg
            .candidates
            .iter()
            .map(|c| c.symbol.to_uppercase())
            .collect();
        let equity_symbols: HashSet<String> = cfg
            .candidates
            .iter()
            .filter(|c| c.asset_class == AssetClass::UsEquity)
            .map(|c| c.symbol.to_uppercase())
            .collect();
        let mut loaded = Self::load_state(
            &state_path,
            &arcus_history_path,
            &bulk_history_path,
            &ondo_history_path,
            &candidate_symbols,
        );
        loaded.enabled = cfg.enabled;
        loaded.rebalance_interval_sec = cfg.rebalance_interval_sec;
        loaded.max_active_positions = cfg.max_active_positions;
        loaded.max_equity_positions = cfg.max_equity_positions;
        loaded.position_notional_usd = cfg.position_notional_usd;

        let http = Client::builder()
            .pool_idle_timeout(Duration::from_secs(75))
            .timeout(Duration::from_secs(10))
            .user_agent(POPDEX_USER_AGENT)
            .build()
            .expect("carry reqwest client");

        let initial_usdt_fx = if (0.90..=1.10).contains(&loaded.usdt_usd_rate) {
            loaded.usdt_usd_rate
        } else {
            1.0
        };
        let boot_ts = now_us();
        let basis_observer = if cfg.basis.mode.is_active() {
            let obs = BasisObserver::new(cfg.basis.clone(), log_dir);
            // Seed existing persisted positions into the cashflow ledger cleanly on startup.
            {
                let mut led = obs.ledger.lock();
                for p in &loaded.active_positions {
                    let s_spec = LegContractSpec::linear_1x(p.short_venue, &p.symbol);
                    let l_spec = LegContractSpec::linear_1x(p.long_venue, &p.symbol);
                    let known = p.short_entry_px > 0.0 && p.long_entry_px > 0.0 && p.qty > 1e-12;
                    led.register_position(&p.position_id, &p.symbol, s_spec, l_spec, !known);
                    if known {
                        let s_fx = if p.short_venue == VenueId::PopDex { initial_usdt_fx } else { 1.0 };
                        let l_fx = if p.long_venue == VenueId::PopDex { initial_usdt_fx } else { 1.0 };
                        let half_rt_fee_usd = p.notional_usd * (p.roundtrip_fee_bps * 0.5 / 1e4);
                        led.ingest_fill(LedgerFillInput {
                            position_id: p.position_id.clone(),
                            account_alias: p.short_venue.account_alias().to_string(),
                            venue: p.short_venue,
                            market: p.symbol.clone(),
                            symbol: p.symbol.clone(),
                            trade_id: format!("boot-open-s-{}", p.position_id),
                            order_id: format!("boot-open-s-{}", p.position_id),
                            client_order_id: String::new(),
                            side: Side::Sell,
                            qty_input: FillQtyInput::Delta { qty_delta: p.qty },
                            price_quote: p.short_entry_px,
                            fee_quote: (half_rt_fee_usd * 0.5) / s_fx.max(1e-9),
                            fee_source: FeeSource::Estimated,
                            is_maker: false,
                            fx_to_usd: s_fx,
                            fx_reliable: true,
                            exchange_ts_us: p.opened_ts_us,
                            recv_ts_us: p.opened_ts_us,
                        });
                        led.ingest_fill(LedgerFillInput {
                            position_id: p.position_id.clone(),
                            account_alias: p.long_venue.account_alias().to_string(),
                            venue: p.long_venue,
                            market: p.symbol.clone(),
                            symbol: p.symbol.clone(),
                            trade_id: format!("boot-open-l-{}", p.position_id),
                            order_id: format!("boot-open-l-{}", p.position_id),
                            client_order_id: String::new(),
                            side: Side::Buy,
                            qty_input: FillQtyInput::Delta { qty_delta: p.qty },
                            price_quote: p.long_entry_px,
                            fee_quote: (half_rt_fee_usd * 0.5) / l_fx.max(1e-9),
                            fee_source: FeeSource::Estimated,
                            is_maker: false,
                            fx_to_usd: l_fx,
                            fx_reliable: true,
                            exchange_ts_us: p.opened_ts_us,
                            recv_ts_us: p.opened_ts_us,
                        });
                        if p.est_cum_funding_usd.abs() > 1e-9 {
                            led.ingest_funding(LedgerFundingInput {
                                position_id: p.position_id.clone(),
                                account_alias: p.short_venue.account_alias().to_string(),
                                venue: p.short_venue,
                                symbol: p.symbol.clone(),
                                settlement_id: format!("boot-est-{}", p.position_id),
                                window_id: (p.last_update_ts_us / 1_000_000) / 3600 * 3600,
                                amount_quote: p.est_cum_funding_usd / s_fx.max(1e-9),
                                fx_to_usd: s_fx,
                                fx_reliable: true,
                                is_settled: false,
                                ts_us: p.last_update_ts_us.max(p.opened_ts_us),
                            });
                        }
                    }
                }
            }
            info!(
                "[CARRY-BASIS] initialized read-only observe sidecar (interval={}ms digest={} seeded_pos={})",
                cfg.basis.observe_interval_ms,
                obs.config_digest,
                loaded.active_positions.len()
            );
            Some(obs)
        } else {
            None
        };
        Arc::new(Self {
            cfg,
            book_stale_ms,
            boot_ts_us: boot_ts,
            shadow_mode,
            state_path,
            arcus_history_path,
            bulk_history_path,
            ondo_history_path,
            candidate_symbols,
            equity_symbols,
            excluded_symbols,
            mode_b_symbols,
            excluded_venue_symbols,
            http,
            books,
            specs,
            adapters,
            risk,
            telemetry,
            state: Arc::new(Mutex::new(loaded)),
            hist_cache: Mutex::new(HashMap::new()),
            usdt_usd_rate: Mutex::new(initial_usdt_fx),
            usdt_usd_rate_ts_us: Mutex::new(boot_ts),
            cloid_seq: AtomicU64::new((boot_ts.max(1) as u64) & 0xFFFF_FFFF_FFFF),
            active_maker: Arc::new(Mutex::new(None)),
            mismatch_streaks: Mutex::new(HashMap::new()),
            naked_orphan_streaks: Mutex::new(HashMap::new()),
            maker_open_skip_streaks: Mutex::new(HashMap::new()),
            action: tokio::sync::Mutex::new(()),
            emergency_preempt: AtomicBool::new(false),
            basis_observer,
            shutdown_rx: Mutex::new(None),
        })
    }

    fn is_venue_symbol_excluded(&self, venue: VenueId, symbol: &str) -> bool {
        let su = symbol.to_uppercase();
        if self.excluded_symbols.contains(&su) {
            return true;
        }
        self.excluded_venue_symbols
            .get(&venue)
            .map(|set| set.contains(&su))
            .unwrap_or(false)
    }

    fn load_state(
        path: &str,
        arcus_history_path: &str,
        bulk_history_path: &str,
        ondo_history_path: &str,
        candidate_symbols: &HashSet<String>,
    ) -> CarryStateFile {
        let mut st = if let Ok(raw) = std::fs::read_to_string(path) {
            match serde_json::from_str::<CarryStateFile>(&raw) {
                Ok(parsed) => {
                    info!(
                        "[CARRY] restored {} active position(s) from {}",
                        parsed.active_positions.len(),
                        path
                    );
                    parsed
                }
                Err(e) => {
                    warn!("[CARRY] failed to parse {}: {}", path, e);
                    CarryStateFile::default()
                }
            }
        } else {
            CarryStateFile::default()
        };

        // Load Arcus, Bulk & Ondo rolling funding histories from dedicated compact files
        if let Ok(raw_hist) = std::fs::read_to_string(arcus_history_path) {
            match serde_json::from_str::<HashMap<String, Vec<(i64, f64)>>>(&raw_hist) {
                Ok(h) => {
                    st.arcus_history = h;
                }
                Err(e) => warn!("[CARRY] failed to parse {}: {}", arcus_history_path, e),
            }
        }
        if let Ok(raw_hist) = std::fs::read_to_string(bulk_history_path) {
            match serde_json::from_str::<HashMap<String, Vec<(i64, f64)>>>(&raw_hist) {
                Ok(h) => {
                    st.bulk_history = h;
                }
                Err(e) => warn!("[CARRY] failed to parse {}: {}", bulk_history_path, e),
            }
        }
        if let Ok(raw_hist) = std::fs::read_to_string(ondo_history_path) {
            match serde_json::from_str::<HashMap<String, Vec<(i64, f64)>>>(&raw_hist) {
                Ok(h) => {
                    st.ondo_history = h;
                }
                Err(e) => warn!("[CARRY] failed to parse {}: {}", ondo_history_path, e),
            }
        }
        if !candidate_symbols.is_empty() {
            let active_syms: HashSet<String> = st
                .active_positions
                .iter()
                .map(|p| p.symbol.to_uppercase())
                .collect();
            st.arcus_history
                .retain(|sym, _| candidate_symbols.contains(sym) || active_syms.contains(sym));
            st.bulk_history
                .retain(|sym, _| candidate_symbols.contains(sym) || active_syms.contains(sym));
            st.ondo_history
                .retain(|sym, _| candidate_symbols.contains(sym) || active_syms.contains(sym));
        }
        for p in &mut st.active_positions {
            p.ensure_identity();
        }
        st
    }

    fn persist_state(&self) {
        let snap = self.state.lock().clone();
        if let Ok(json) = serde_json::to_string_pretty(&snap) {
            if let Some(parent) = std::path::Path::new(&self.state_path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let tmp = format!("{}.tmp", self.state_path);
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &self.state_path);
            }
        }
    }

    fn persist_arcus_history(&self) {
        let (arc_hist, blk_hist, ond_hist) = {
            let st = self.state.lock();
            (
                st.arcus_history.clone(),
                st.bulk_history.clone(),
                st.ondo_history.clone(),
            )
        };
        if let Ok(json) = serde_json::to_string(&arc_hist) {
            if let Some(parent) = std::path::Path::new(&self.arcus_history_path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let tmp = format!("{}.tmp", self.arcus_history_path);
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &self.arcus_history_path);
            }
        }
        if !blk_hist.is_empty() {
            if let Ok(json) = serde_json::to_string(&blk_hist) {
                if let Some(parent) = std::path::Path::new(&self.bulk_history_path).parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let tmp = format!("{}.tmp", self.bulk_history_path);
                if std::fs::write(&tmp, json).is_ok() {
                    let _ = std::fs::rename(&tmp, &self.bulk_history_path);
                }
            }
        }
        if !ond_hist.is_empty() {
            if let Ok(json) = serde_json::to_string(&ond_hist) {
                if let Some(parent) = std::path::Path::new(&self.ondo_history_path).parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let tmp = format!("{}.tmp", self.ondo_history_path);
                if std::fs::write(&tmp, json).is_ok() {
                    let _ = std::fs::rename(&tmp, &self.ondo_history_path);
                }
            }
        }
    }

    pub fn is_active_symbol(&self, symbol: &str) -> bool {
        if self
            .state
            .lock()
            .active_positions
            .iter()
            .any(|p| p.symbol.eq_ignore_ascii_case(symbol))
        {
            return true;
        }
        self.active_maker
            .lock()
            .as_ref()
            .map(|m| m.symbol.eq_ignore_ascii_case(symbol))
            .unwrap_or(false)
    }

    /// Route an incoming private fill from `ArbEngine::handle_private_event` directly to an in-flight
    /// Carry Maker order in 0ms. Returns `true` if consumed by Carry so Mode B skips double-hedging!
    pub fn on_fill(&self, fill: &FillEvent) -> bool {
        let guard = self.active_maker.lock();
        let Some(slot) = guard.as_ref() else {
            return false;
        };
        if slot.venue != fill.venue
            || !slot.symbol.eq_ignore_ascii_case(&fill.symbol)
            || slot.side != fill.side
        {
            return false;
        }
        let oid_match = slot
            .order_id
            .as_deref()
            .map(|o| !o.is_empty() && o == fill.order_id)
            .unwrap_or(false);
        let cloid_match = !fill.client_order_id.is_empty() && fill.client_order_id == slot.cloid;
        let pending_ack_match = slot.order_id.is_none();
        if oid_match || cloid_match || pending_ack_match {
            let _ = slot.fill_tx.send(fill.clone());
            return true;
        }
        false
    }

    /// Forward terminal order updates (Canceled / Rejected / Filled) to any active Carry Maker waiter.
    pub fn on_order_update(&self, u: &OrderUpdateEvent) {
        let guard = self.active_maker.lock();
        let Some(slot) = guard.as_ref() else {
            return;
        };
        if slot.venue != u.venue || !slot.symbol.eq_ignore_ascii_case(&u.symbol) {
            return;
        }
        let oid_match = slot
            .order_id
            .as_deref()
            .map(|o| !o.is_empty() && o == u.order_id)
            .unwrap_or(false);
        let cloid_match = !u.client_order_id.is_empty() && u.client_order_id == slot.cloid;
        if oid_match || cloid_match {
            let _ = slot.status_tx.send(Some(u.status));
        }
    }

    /// Return order IDs currently managed by Carry on `venue` so `audit_orphan_orders` never prunes them.
    pub fn active_maker_order_ids(&self, venue: VenueId) -> Vec<String> {
        let guard = self.active_maker.lock();
        match guard.as_ref() {
            Some(slot) if slot.venue == venue => slot.order_id.iter().cloned().collect(),
            _ => Vec::new(),
        }
    }

    /// Best-effort cancel of any resting Carry Maker order (called on graceful shutdown / emergency cancel).
    pub async fn cancel_active_maker(&self) {
        let maybe = {
            let guard = self.active_maker.lock();
            guard.as_ref().and_then(|slot| {
                slot.order_id
                    .as_ref()
                    .map(|oid| (slot.venue, slot.symbol.clone(), oid.clone(), slot.cloid.clone()))
            })
        };
        if let Some((venue, sym, oid, cloid)) = maybe {
            if let Some(adp) = self.adapters.get(&venue) {
                let _ = adp.cancel_order(&sym, &oid, &cloid).await;
            }
        }
    }

    fn is_shutdown(&self) -> bool {
        self.shutdown_rx
            .lock()
            .as_ref()
            .map(|rx| *rx.borrow())
            .unwrap_or(false)
    }

    fn is_equity_symbol(&self, sym: &str) -> bool {
        self.equity_symbols.contains(&sym.to_uppercase())
    }

    fn slot_counts(&self, positions: &[CarryPosition]) -> (usize, usize) {
        let mut cr = 0usize;
        let mut eq = 0usize;
        for p in positions {
            if self.is_equity_symbol(&p.symbol) {
                eq += 1;
            } else {
                cr += 1;
            }
        }
        (cr, eq)
    }

    /// Count active positions that belong to `entry_allowed_venues` (core venues).
    /// When `entry_allowed_venues` is set (Goal B venue consolidation), legacy positions on paused
    /// draining venues (e.g. Arcus / PopDEX / Backpack / HL-XYZ / Lighter-RH) are excluded from the
    /// new-entry slot cap so core venues (HL / Lighter-Main / Bulk) can still deploy idle margin up
    /// to `max_active_positions` while legacy positions wind down naturally.
    fn entry_slot_counts(&self, positions: &[CarryPosition]) -> (usize, usize) {
        count_entry_slots(&self.cfg, &self.equity_symbols, positions)
    }

    pub fn summary(&self) -> CarryStatusSummary {
        let st = self.state.lock();
        CarryStatusSummary {
            active_count: st.active_positions.len(),
            notional_usd: st.portfolio_notional_usd,
            weighted_apr_pct: st.weighted_live_apr_pct,
            est_daily_usd: st.est_daily_usd,
            total_accrued_usd: st.total_est_accrued_usd,
        }
    }

    /// Immediately record filled qty in `RiskManager` for venues without WS `PrivateEvent::Fill`
    /// (`LighterMain` & `LighterRh`), so `net_delta` clears in 0ms instead of staying phantom-unhedged
    /// for up to `reconcile_sec` (15s > 10s Level-4 exposure breaker window!).
    /// Venues with WS `PrivateEvent::Fill` (HL/Arcus/PopDEX/Bulk) already call `risk.apply_fill` in `engine.rs`.
    #[inline]
    fn record_non_ws_taker_fill(&self, venue: VenueId, symbol: &str, side: Side, qty: f64) {
        if qty > 1e-12 && is_lighter_venue(venue) {
            self.risk.lock().apply_fill(venue, symbol, side, qty);
        }
    }

    fn next_cloid(&self, venue: VenueId) -> String {
        let id = self.cloid_seq.fetch_add(1, Ordering::Relaxed) + 1;
        match venue {
            VenueId::EntropyIo | VenueId::HlMain | VenueId::HlXyz => format!("0x{:032x}", id),
            VenueId::PopDex => format!("carry-pd-{id}"),
            _ => format!("carry-{id}"),
        }
    }

    /// Background task spawned by `ArbEngine::run`. Runs initial scan shortly after boot,
    /// then scans & rebalances every `rebalance_interval_sec` without ever blocking Mode B!
    pub fn spawn(self: &Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        *self.shutdown_rx.lock() = Some(shutdown.clone());
        if let Some(obs) = &self.basis_observer {
            obs.sink.spawn_writer(shutdown.clone());
            self.spawn_basis_observer(shutdown.clone());
        }
        let this = Arc::clone(self);
        tokio::spawn(async move {
            // Brief startup warm-up so WS L2 books & initial account snapshots settle
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(8)) => {}
                _ = shutdown.changed() => {
                    if *shutdown.borrow() { return; }
                }
            }
            let cadence = Duration::from_secs(this.cfg.rebalance_interval_sec.max(60));
            let mut iv = tokio::time::interval(cadence);
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut safety_shutdown = shutdown.clone();
            let safety = async {
                let mut ticks = tokio::time::interval(Duration::from_secs(15));
                ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                ticks.tick().await;
                let mut last = Instant::now();
                let mut count = 0u64;
                loop {
                    tokio::select! {
                        _ = safety_shutdown.changed() => break,
                        _ = ticks.tick() => {}
                    }
                    if this.is_shutdown() { break; }
                    // Independent lock-free 15s detection clock (§05 & §08 #7):
                    // NEVER waits behind a 55s routine Maker order!
                    let gap = last.elapsed().as_secs_f64();
                    last = Instant::now();
                    this.telemetry.set_gauge("arb_carry_guard_detect_gap_sec", gap);
                    if let Some(obs) = &this.basis_observer {
                        obs.record_guard_detect_gap(gap);
                    }
                    if gap > 20.0 {
                        warn!("[CARRY-GUARD] delayed detect gap={:.1}s", gap);
                    } else if count % 20 == 0 {
                        info!("[CARRY-GUARD] detect_gap={:.1}s", gap);
                    }
                    count += 1;

                    let detected_exits = this.detect_emergency_liq_guards();
                    if !detected_exits.is_empty() {
                        // Signal any resting routine Maker order to stop renewing, cancel,
                        // confirm & hedge any late fill, then release `action` lock!
                        this.emergency_preempt.store(true, Ordering::SeqCst);
                        let wait_start = Instant::now();
                        let _action = this.action.lock().await;
                        let wait_s = wait_start.elapsed().as_secs_f64();
                        if wait_s > 1.0 {
                            info!(
                                "[CARRY-GUARD] acquired single executor lock after {:.2}s preemption wait",
                                wait_s
                            );
                        }
                        if !this.is_shutdown() {
                            // Re-check against fresh post-cancel/post-fill real positions
                            let confirmed_exits = this.detect_emergency_liq_guards();
                            if !confirmed_exits.is_empty() {
                                this.execute_emergency_exits(confirmed_exits).await;
                            }
                        }
                        this.emergency_preempt.store(false, Ordering::SeqCst);
                        this.persist_state();
                    } else if let Ok(_action) = this.action.try_lock() {
                        if !this.is_shutdown() {
                            this.run_delta_heal_checks().await;
                            this.check_untracked_naked_single_legs().await;
                            this.persist_state();
                        }
                    } else {
                        // Routine Maker order holds `action` — still persist fresh 15s safety telemetry!
                        this.persist_state();
                    }
                }
            };
            let scans = async {
                loop {
                    tokio::select! {
                        _ = shutdown.changed() => break,
                        _ = iv.tick() => {
                            if this.is_shutdown() { break; }
                            if let Err(e) = this.step_once().await {
                                warn!("[CARRY] scan cycle error: {}", e);
                            }
                        }
                    }
                }
            };
            tokio::join!(safety, scans);
            this.persist_state();
        });
    }

    /// Independent 1Hz basis observer task + optional low-priority `exit_live` executor (§05 & §06).
    /// The 1Hz observer copies snapshots briefly and drops all read locks immediately before compute/IO;
    /// it NEVER acquires `self.action`. In `exit_live` mode, confirmed routine exit intents are sent
    /// via a bounded non-blocking channel to a separate low-priority executor that only acts via
    /// `self.action.try_lock()` and yields immediately whenever `emergency_preempt` fires.
    fn spawn_basis_observer(self: &Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        // Dedicated 45s read-only USDT/USD FX refresher so PopDEX quotes stay continuously fresh
        // (well inside `fx_stale_ms = 120_000`) without blocking the 1Hz observer loop.
        let this_fx = Arc::clone(self);
        let mut fx_shutdown = shutdown.clone();
        tokio::spawn(async move {
            let mut fx_iv = tokio::time::interval(Duration::from_secs(45));
            fx_iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = fx_shutdown.changed() => {
                        if *fx_shutdown.borrow() { break; }
                    }
                    _ = fx_iv.tick() => {
                        if this_fx.is_shutdown() { break; }
                        let _ = this_fx.refresh_usdt_usd_rate().await;
                    }
                }
            }
        });

        // Bounded-1 non-blocking intent channel for `exit_live` mode (zero queueing/backlog).
        let live_tx = if self.cfg.basis.mode.is_exit_live() {
            let (tx, mut rx) = mpsc::channel::<LiveBasisExitIntent>(1);
            let this_exec = Arc::clone(self);
            let mut exec_shutdown = shutdown.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = exec_shutdown.changed() => {
                            if *exec_shutdown.borrow() { break; }
                        }
                        maybe_intent = rx.recv() => {
                            let Some(intent) = maybe_intent else { break; };
                            if this_exec.is_shutdown() { break; }
                            this_exec.execute_live_basis_exit(intent).await;
                        }
                    }
                }
            });
            Some(tx)
        } else {
            None
        };

        let this = Arc::clone(self);
        tokio::spawn(async move {
            let interval_ms = this.cfg.basis.observe_interval_ms.clamp(250, 10_000);
            let mut iv = tokio::time::interval(Duration::from_millis(interval_ms));
            iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut persist_counter = 0u64;
            loop {
                tokio::select! {
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() { break; }
                    }
                    _ = iv.tick() => {
                        if this.is_shutdown() { break; }
                        let maybe_intent = this.observe_basis_tick(None);
                        if let (Some(tx), Some(intent)) = (&live_tx, maybe_intent) {
                            let _ = tx.try_send(intent);
                        }
                        persist_counter += 1;
                        if persist_counter % 60 == 0 {
                            this.sample_candidate_history_once();
                            if let Some(obs) = &this.basis_observer {
                                obs.persist_history();
                            }
                        }
                        if persist_counter % 5 == 0 {
                            if let Some(obs) = &this.basis_observer {
                                obs.persist_snapshot();
                                let snap = obs.snapshot();
                                this.telemetry.set_gauge("arb_basis_events_written", snap.sink.events_written as f64);
                                this.telemetry.set_gauge("arb_basis_quote_dropped", snap.sink.quote_dropped as f64);
                                this.telemetry.set_gauge("arb_basis_write_errors", snap.sink.write_errors as f64);
                                this.telemetry.set_gauge("arb_basis_fill_gaps", snap.sink.fill_gaps as f64);
                                this.telemetry.set_gauge("arb_basis_history_samples", snap.history_samples as f64);
                                this.telemetry.update_basis_health(json!({
                                    "mode": snap.mode,
                                    "config_digest": snap.config_digest,
                                    "observation_ticks": snap.observation_ticks,
                                    "history_groups": snap.history_groups,
                                    "history_samples": snap.history_samples,
                                    "last_guard_detect_gap_sec": snap.last_guard_detect_gap_sec,
                                    "max_guard_detect_gap_sec": snap.max_guard_detect_gap_sec,
                                    "events_written": snap.sink.events_written,
                                    "ledger_written": snap.sink.ledger_written,
                                    "quote_coalesced": snap.sink.quote_coalesced,
                                    "quote_dropped": snap.sink.quote_dropped,
                                    "fill_gaps": snap.sink.fill_gaps,
                                    "fill_gap_active": snap.sink.fill_gap_active,
                                    "write_errors": snap.sink.write_errors,
                                    "active_exit_views": snap.active_exit_views.len(),
                                    "live_exit_stats": snap.live_exit_stats,
                                }));
                            }
                        }
                    }
                }
            }
            if let Some(obs) = &this.basis_observer {
                obs.persist_history();
                obs.persist_snapshot();
                obs.sink.flush_all_sync();
            }
        });
    }

    /// Low-priority single-executor handler for confirmed `exit_live` routine basis take-profit intents.
    /// Strictly uses `self.action.try_lock()` so it NEVER queues behind or delays emergency protection,
    /// delta-heals, or scheduled rebalances; re-validates versioned intent and executes patient Maker+Hedge.
    async fn execute_live_basis_exit(&self, intent: LiveBasisExitIntent) {
        let Some(obs) = &self.basis_observer else {
            return;
        };
        if !obs.cfg.mode.is_exit_live()
            || self.shadow_mode
            || self.is_shutdown()
            || self.emergency_preempt.load(Ordering::SeqCst)
            || self.risk.lock().global_halted
        {
            return;
        }
        let Ok(_action_guard) = self.action.try_lock() else {
            obs.live_exit_stats.lock().skipped_busy += 1;
            return;
        };
        if self.emergency_preempt.load(Ordering::SeqCst) || self.risk.lock().global_halted {
            return;
        }

        let live_pos = {
            let st = self.state.lock();
            st.active_positions
                .iter()
                .find(|p| {
                    p.position_id == intent.versioned.position_id
                        && p.symbol == intent.symbol
                        && p.short_venue == intent.short_venue
                        && p.long_venue == intent.long_venue
                })
                .cloned()
        };
        let Some(pos) = live_pos else {
            obs.live_exit_stats.lock().skipped_stale += 1;
            return;
        };

        let now = now_us();
        if let Err(why) = validate_versioned_intent(
            &intent.versioned,
            &pos.position_id,
            pos.version.max(1),
            now,
            false,
            obs.sink.is_fill_gap_active(),
            false,
        ) {
            debug!(
                "[CARRY-BASIS-LIVE-SKIP] {} tier={} reason={:?}",
                pos.symbol, intent.tier_label, why
            );
            obs.live_exit_stats.lock().skipped_stale += 1;
            return;
        }

        // Enforce per-position retry cooldown BEFORE execution so an unfilled Maker wait won't spam orders.
        obs.record_live_exit_cooldown(&pos.position_id, now);
        obs.live_exit_stats.lock().triggered += 1;

        info!(
            "[CARRY-BASIS-LIVE-EXIT] {} ({} S / {} L) tier={} qty={:.6}/{:.6} net_basis={:+.2}bp (req>={:.1}bp) est_pnl=${:+.3} live_apr={:+.1}%",
            pos.symbol,
            pos.short_venue,
            pos.long_venue,
            intent.tier_label,
            intent.qty,
            pos.qty,
            intent.net_basis_bps,
            intent.required_net_basis_bps,
            intent.trade_net_pnl_usd,
            pos.last_live_apr_pct
        );

        let (outcome, removed_from_state) = self
            .close_carry_position_qty(
                &pos,
                "basis_convergence_tp",
                Some(intent.qty),
                Some(intent.required_net_basis_bps),
            )
            .await;

        let done_ts = now_us();
        match outcome {
            CloseOutcome::FullyClosed { .. } => {
                obs.record_live_exit_fill_ts(done_ts);
                {
                    let mut st = obs.live_exit_stats.lock();
                    st.filled_full += 1;
                    st.last_exit_symbol = Some(pos.symbol.clone());
                    st.last_exit_ts_us = Some(done_ts);
                    st.last_exit_tier = Some(intent.tier_label.clone());
                }
                if removed_from_state && obs.cfg.live_exit_reopen_cooldown_sec > 0 {
                    self.risk
                        .lock()
                        .pause_symbol(&pos.symbol, obs.cfg.live_exit_reopen_cooldown_sec);
                    info!(
                        "[CARRY-BASIS-LIVE-COOLDOWN] {} paused for {}s after full basis TP exit",
                        pos.symbol, obs.cfg.live_exit_reopen_cooldown_sec
                    );
                }
                self.persist_state();
                obs.persist_snapshot();
            }
            CloseOutcome::PartiallyReduced { .. } => {
                obs.record_live_exit_fill_ts(done_ts);
                {
                    let mut st = obs.live_exit_stats.lock();
                    st.filled_partial += 1;
                    st.last_exit_symbol = Some(pos.symbol.clone());
                    st.last_exit_ts_us = Some(done_ts);
                    st.last_exit_tier = Some(intent.tier_label.clone());
                }
                self.persist_state();
                obs.persist_snapshot();
            }
            CloseOutcome::NeedsReconcile { matched_qty, .. } if matched_qty > 1e-12 => {
                obs.record_live_exit_fill_ts(done_ts);
                {
                    let mut st = obs.live_exit_stats.lock();
                    st.filled_partial += 1;
                    st.last_exit_symbol = Some(pos.symbol.clone());
                    st.last_exit_ts_us = Some(done_ts);
                    st.last_exit_tier = Some(intent.tier_label.clone());
                }
                self.persist_state();
                obs.persist_snapshot();
            }
            _ => {
                obs.live_exit_stats.lock().unfilled_maker += 1;
            }
        }
    }

    /// Periodically sample top scanned non-held candidates on the 60s history grid (lock-free, zero writes)
    /// so entry second-score observations accumulate continuous 1h-horizon spread distributions.
    fn sample_candidate_history_once(&self) {
        let Some(obs) = &self.basis_observer else {
            return;
        };
        let targets = obs.candidate_targets.lock().clone();
        if targets.is_empty() {
            return;
        }
        let now = now_us();
        let needed_keys: Vec<(VenueId, String)> = targets
            .iter()
            .flat_map(|t| [(t.short_venue, t.symbol.clone()), (t.long_venue, t.symbol.clone())])
            .collect();
        let specs_copy: HashMap<(VenueId, String), InstrumentSpec> = {
            let specs = self.specs.read();
            needed_keys
                .iter()
                .filter_map(|k| specs.get(k).cloned().map(|sp| (k.clone(), sp)))
                .collect()
        };
        let depth_n = obs.cfg.depth_levels_recorded.clamp(3, 25);
        let books_copy: HashMap<(VenueId, String), arb_core::BookDepthSnapshot> = {
            let books = self.books.read();
            needed_keys
                .iter()
                .filter_map(|k| books.get(k).map(|b| (k.clone(), b.depth_snapshot(depth_n))))
                .collect()
        };
        let stream_ok_map: HashMap<VenueId, bool> = {
            let rm = self.risk.lock();
            needed_keys
                .iter()
                .map(|(v, _)| (*v, !rm.is_venue_circuit_open(*v)))
                .collect()
        };
        let usdt_fx = *self.usdt_usd_rate.lock();
        let fx_ts_us = *self.usdt_usd_rate_ts_us.lock();
        let max_hist_h = obs.cfg.history_hours.iter().copied().max().unwrap_or(72);

        for t in &targets {
            let (Some(ss), Some(ls), Some(sb), Some(lb)) = (
                specs_copy.get(&(t.short_venue, t.symbol.clone())),
                specs_copy.get(&(t.long_venue, t.symbol.clone())),
                books_copy.get(&(t.short_venue, t.symbol.clone())),
                books_copy.get(&(t.long_venue, t.symbol.clone())),
            ) else {
                continue;
            };
            let ref_px = match (sb.bbo(), lb.bbo()) {
                (Some(a), Some(b)) => 0.5 * (a.mid + b.mid),
                _ => continue,
            };
            let target_qty = compute_common_qty(t.target_notional_usd, ref_px, ss, ls)
                .unwrap_or_else(|| if ref_px > 0.0 { t.target_notional_usd / ref_px } else { 0.0 });
            if target_qty <= 1e-12 {
                continue;
            }
            let s_contract = LegContractSpec::linear_1x(t.short_venue, &t.symbol);
            let l_contract = LegContractSpec::linear_1x(t.long_venue, &t.symbol);
            let (s_fee_bps, l_fee_bps) = match t.maker_leg {
                Some(v) if v == t.short_venue => (ss.maker_fee_bps, ls.taker_fee_bps),
                Some(v) if v == t.long_venue => (ss.taker_fee_bps, ls.maker_fee_bps),
                _ => (ss.taker_fee_bps, ls.taker_fee_bps),
            };
            let quote_ctx = PairQuoteContext {
                symbol: &t.symbol,
                short_spec: ss,
                long_spec: ls,
                short_contract: &s_contract,
                long_contract: &l_contract,
                short_book: sb,
                long_book: lb,
                short_stream_ok: stream_ok_map.get(&t.short_venue).copied().unwrap_or(true),
                long_stream_ok: stream_ok_map.get(&t.long_venue).copied().unwrap_or(true),
                usdt_usd_rate: usdt_fx,
                fx_updated_ts_us: fx_ts_us,
                now_us: now,
                book_stale_ms: self.book_stale_ms,
                max_leg_skew_ms: obs.cfg.max_leg_skew_ms,
                fx_stale_ms: obs.cfg.fx_stale_ms,
                short_fee_bps: s_fee_bps,
                long_fee_bps: l_fee_bps,
                fee_source: FeeSource::Estimated,
            };
            if let (Ok(ent_q), Ok(ex_q)) = (
                crate::basis::evaluate_pair_quote(&quote_ctx, QuoteDirection::Entry, target_qty),
                crate::basis::evaluate_pair_quote(&quote_ctx, QuoteDirection::Exit, target_qty),
            ) {
                let group_key = HistoryGroupKey {
                    symbol: t.symbol.to_uppercase(),
                    short_venue: t.short_venue,
                    long_venue: t.long_venue,
                    session: SessionBucket::classify(t.asset_class, now),
                    size_bucket_usd: size_bucket_usd(t.target_notional_usd),
                };
                obs.history.lock().record_sample(
                    group_key,
                    now,
                    ent_q.spread_bps,
                    ex_q.exit_x_bps,
                    max_hist_h,
                );
            }
        }
    }

    /// Pure read-only 15-second single-leg anti-liquidation detection (zero I/O, never holds `action`).
    /// Updates live safety telemetry in `state` and returns any positions requiring emergency unwind.
    fn detect_emergency_liq_guards(
        &self,
    ) -> Vec<(CarryPosition, &'static str, SingleLegSafetySnapshot)> {
        let active: Vec<CarryPosition> = self.state.lock().active_positions.clone();
        if active.is_empty() {
            return Vec::new();
        }

        let mut immediate_exits: Vec<(CarryPosition, &'static str, SingleLegSafetySnapshot)> =
            Vec::new();
        let mut margin_distressed: HashMap<VenueId, (f64, CarryPosition, SingleLegSafetySnapshot)> =
            HashMap::new();
        let mut liq_distressed: HashMap<VenueId, (f64, CarryPosition, SingleLegSafetySnapshot)> =
            HashMap::new();
        let mut telemetry_updates: Vec<(String, SingleLegSafetySnapshot)> = Vec::new();

        for pos in active {
            let (s_mark, l_mark) = {
                let books = self.books.read();
                let sm = books
                    .get(&(pos.short_venue, pos.symbol.clone()))
                    .and_then(|b| b.bbo())
                    .map(|b| b.mid);
                let lm = books
                    .get(&(pos.long_venue, pos.symbol.clone()))
                    .and_then(|b| b.bbo())
                    .map(|b| b.mid);
                (sm, lm)
            };
            let (s_liq, l_liq, s_free, l_free, s_free_usd, l_free_usd) = {
                let rm = self.risk.lock();
                (
                    rm.liq_price(pos.short_venue, &pos.symbol),
                    rm.liq_price(pos.long_venue, &pos.symbol),
                    rm.effective_free_margin_ratio(pos.short_venue),
                    rm.effective_free_margin_ratio(pos.long_venue),
                    rm.effective_free_collateral(pos.short_venue),
                    rm.effective_free_collateral(pos.long_venue),
                )
            };

            let (dec, snap) = evaluate_single_leg_safety_with_collateral(
                &self.cfg, &pos, s_mark, l_mark, s_liq, l_liq, s_free, l_free, s_free_usd, l_free_usd,
            );
            telemetry_updates.push((pos.symbol.clone(), snap));

            match dec {
                ExitDecision::Hold => {}
                ExitDecision::Exit("low_venue_margin_guard") => {
                    if let Some(dv) = snap.distressed_venue {
                        let pool_key = canonical_pool_venue(dv);
                        let adverse_move = if dv == pos.short_venue {
                            snap.short_move_pct
                        } else {
                            -snap.long_move_pct
                        };
                        let stress =
                            adverse_move * 2.0 - pos.last_live_apr_pct.clamp(-50.0, 120.0) * 0.5;
                        let replace = margin_distressed
                            .get(&pool_key)
                            .map(|(prev_s, _, _)| stress > *prev_s)
                            .unwrap_or(true);
                        if replace {
                            margin_distressed.insert(pool_key, (stress, pos, snap));
                        }
                    }
                }
                ExitDecision::Exit("liq_distance_guard") => {
                    let d = snap.min_liq_dist_pct.unwrap_or(0.0);
                    if d < CRITICAL_LIQ_DIST_PCT || snap.liq_distressed_venue.is_none() {
                        immediate_exits.push((pos, "liq_distance_guard", snap));
                    } else if let Some(dv) = snap.liq_distressed_venue {
                        let pool_key = canonical_pool_venue(dv);
                        let prio = liq_unwind_priority_score(&pos, &snap, dv, now_us());
                        let replace = liq_distressed
                            .get(&pool_key)
                            .map(|(prev_p, _, _)| prio > *prev_p)
                            .unwrap_or(true);
                        if replace {
                            liq_distressed.insert(pool_key, (prio, pos, snap));
                        }
                    }
                }
                ExitDecision::Exit(reason) => {
                    immediate_exits.push((pos, reason, snap));
                }
            }
        }

        {
            let mut st = self.state.lock();
            for (sym, snap) in &telemetry_updates {
                if let Some(p) = st.active_positions.iter_mut().find(|x| &x.symbol == sym) {
                    p.short_move_pct = snap.short_move_pct;
                    p.min_liq_dist_pct = snap.min_liq_dist_pct;
                    p.min_venue_free_ratio = snap.min_venue_free_ratio;
                }
            }
        }

        merge_throttled_pool_safety_exits(&mut immediate_exits, liq_distressed, margin_distressed);
        immediate_exits
    }

    /// Execute confirmed emergency unwinds while holding `self.action`.
    async fn execute_emergency_exits(
        &self,
        immediate_exits: Vec<(CarryPosition, &'static str, SingleLegSafetySnapshot)>,
    ) {
        for (pos, reason, snap) in immediate_exits {
            warn!(
                "[CARRY-SAFETY-EXIT] {} ({} S / {} L) TRIGGERED reason={} | short_move={:+.1}% long_move={:+.1}% min_liq_dist={:?}% min_free_margin={:?}% liq_venue={:?} margin_venue={:?} leg_usd={:.2}",
                pos.symbol,
                pos.short_venue,
                pos.long_venue,
                reason,
                snap.short_move_pct,
                snap.long_move_pct,
                snap.min_liq_dist_pct.map(|x| (x * 10.0).round() / 10.0),
                snap.min_venue_free_ratio.map(|x| (x * 1000.0).round() / 10.0),
                snap.liq_distressed_venue,
                snap.distressed_venue,
                pos.notional_usd,
            );
            if self.shadow_mode {
                continue;
            }
            self.telemetry.notify_telegram_key(
                "arb.carry_safety_exit",
                format!(
                    "[CARRY-SAFETY-EXIT] {} reason={} short_move={:+.1}% liq_dist={:?}%",
                    pos.symbol, reason, snap.short_move_pct, snap.min_liq_dist_pct
                ),
            );
            self.close_carry_position(&pos, reason).await;
            self.risk.lock().pause_symbol(&pos.symbol, 3600);
        }
    }

    /// P0-2 Carry Delta-Mismatch Auto-Healer (runs only when `self.action` is idle).
    async fn run_delta_heal_checks(&self) {
        let active: Vec<CarryPosition> = self.state.lock().active_positions.clone();
        if active.is_empty() {
            return;
        }
        for pos in active {
            let (s_mark, l_mark) = {
                let books = self.books.read();
                let sm = books
                    .get(&(pos.short_venue, pos.symbol.clone()))
                    .and_then(|b| b.bbo())
                    .map(|b| b.mid);
                let lm = books
                    .get(&(pos.long_venue, pos.symbol.clone()))
                    .and_then(|b| b.bbo())
                    .map(|b| b.mid);
                (sm, lm)
            };
            let (s_pos, l_pos, s_sync_us, l_sync_us) = {
                let rm = self.risk.lock();
                (
                    rm.position(pos.short_venue, &pos.symbol),
                    rm.position(pos.long_venue, &pos.symbol),
                    rm.accounts.get(&pos.short_venue).map(|a| a.last_sync_us).unwrap_or(0),
                    rm.accounts.get(&pos.long_venue).map(|a| a.last_sync_us).unwrap_or(0),
                )
            };
            let last_trade_ts = pos.last_trade_ts_us.max(pos.opened_ts_us);
            let maker_busy = self
                .active_maker
                .lock()
                .as_ref()
                .map(|m| m.symbol == pos.symbol)
                .unwrap_or(false);
            let heal_allowed = should_allow_delta_heal(
                now_us(),
                last_trade_ts,
                s_sync_us,
                l_sync_us,
                maker_busy,
            );
            let mid_opt = s_mark.or(l_mark);
            if !heal_allowed {
                self.mismatch_streaks.lock().remove(&pos.symbol);
                continue;
            }
            if let Some(mid) = mid_opt.filter(|&m| m > 0.0) {
                let s_open = (-s_pos).max(0.0);
                let l_open = l_pos.max(0.0);
                let diff_qty = (s_open - l_open).abs();
                let diff_usd = diff_qty * mid;
                if diff_usd >= 15.0 {
                    let short_heavy = s_open > l_open;
                    let streak = {
                        let mut ms = self.mismatch_streaks.lock();
                        let entry = ms.entry(pos.symbol.clone()).or_insert((short_heavy, 0));
                        if entry.0 == short_heavy {
                            entry.1 += 1;
                        } else {
                            *entry = (short_heavy, 1);
                        }
                        entry.1
                    };
                    if streak >= 3 && !self.shadow_mode {
                        let (trim_v, trim_side) = if short_heavy {
                            (pos.short_venue, Side::Buy)
                        } else {
                            (pos.long_venue, Side::Sell)
                        };
                        let heal_ctx = {
                            let adp = self.adapters.get(&trim_v).cloned();
                            let spec = self
                                .specs
                                .read()
                                .get(&(trim_v, pos.symbol.clone()))
                                .cloned();
                            let bbo = self
                                .books
                                .read()
                                .get(&(trim_v, pos.symbol.clone()))
                                .and_then(|b| b.bbo());
                            (adp, spec, bbo)
                        };
                        if let (Some(adp), Some(spec), Some(bbo)) = heal_ctx {
                            let tq = spec.floor_qty(diff_qty);
                            if tq >= spec.min_base {
                                warn!(
                                    "[CARRY-DELTA-HEAL] {} on-chain mismatch s={:.6} l={:.6} (diff=${:.2}) confirmed 45s — trimming {:.6} on {} ({})!",
                                    pos.symbol, s_open, l_open, diff_usd, tq, trim_v, trim_side
                                );
                                if is_lighter_venue(trim_v) {
                                    adp.sync_nonce_before_hedge().await;
                                }
                                let slip_h = (self.cfg.slippage_bps * 2.0) / 1e4;
                                let tpx = match trim_side {
                                    Side::Buy => spec.round_price(bbo.ask_px * (1.0 + slip_h), true),
                                    Side::Sell => spec.round_price(bbo.bid_px * (1.0 - slip_h), false),
                                };
                                let res = adp
                                    .send_taker_ioc(TakerOrderReq {
                                        symbol: pos.symbol.clone(),
                                        side: trim_side,
                                        qty: tq,
                                        limit_px: tpx,
                                        reduce_only: true,
                                        client_order_id: self.next_cloid(trim_v),
                                        is_hedge_priority: true,
                                    })
                                    .await;
                                self.record_non_ws_taker_fill(
                                    trim_v,
                                    &pos.symbol,
                                    trim_side,
                                    res.filled_qty,
                                );
                                warn!(
                                    "[CARRY-DELTA-HEAL-DONE] {} {} filled={:.6}/{:.6} err={:?}",
                                    pos.symbol, trim_v, res.filled_qty, tq, res.err
                                );
                                let heal_ts = now_us();
                                let trimmed_matched = s_open.min(l_open);
                                {
                                    let mut st = self.state.lock();
                                    if let Some(p) = st.active_positions.iter_mut().find(|x| x.symbol == pos.symbol) {
                                        p.last_trade_ts_us = heal_ts;
                                        if res.filled_qty > 1e-12 && trimmed_matched > 1e-12 {
                                            p.qty = trimmed_matched;
                                            p.notional_usd = trimmed_matched * mid;
                                            p.version = p.version.saturating_add(1);
                                        }
                                    }
                                }
                                self.telemetry.notify_telegram_key(
                                    "arb.carry_delta_heal",
                                    format!(
                                        "⚠️ [套利 Delta 自动对齐] {} 检测到单腿失衡 ${:.2} (s={:.4} / l={:.4})，已自动裁齐 {} {:.4}/{:.4}",
                                        pos.symbol, diff_usd, s_open, l_open, trim_v, res.filled_qty, tq
                                    ),
                                );
                                self.mismatch_streaks.lock().remove(&pos.symbol);
                            }
                        }
                    }
                } else {
                    self.mismatch_streaks.lock().remove(&pos.symbol);
                }
            }
        }
    }

    /// Read-only basis observation pass over active positions (copies snapshots briefly and drops all locks
    /// before evaluation or event serialization; never touches `self.action`). In `exit_live` mode (when
    /// called from the 1Hz observer tick with `original_exit_map.is_none()`), returns the single highest-edge
    /// confirmed `LiveBasisExitIntent` for low-priority Maker+Hedge execution.
    fn observe_basis_tick(
        &self,
        original_exit_map: Option<&HashMap<String, String>>,
    ) -> Option<LiveBasisExitIntent> {
        let Some(obs) = &self.basis_observer else {
            return None;
        };
        let now = now_us();
        obs.inc_observation_tick();

        // 1. Copy state briefly and release lock immediately
        let active: Vec<CarryPosition> = self.state.lock().active_positions.clone();
        let active_ids: Vec<String> = active.iter().map(|p| p.position_id.clone()).collect();
        obs.prune_closed_exit_views(&active_ids);
        if active.is_empty() {
            return None;
        }

        // 2. Copy needed specs briefly and release lock immediately
        let needed_keys: Vec<(VenueId, String)> = active
            .iter()
            .flat_map(|p| [(p.short_venue, p.symbol.clone()), (p.long_venue, p.symbol.clone())])
            .collect();
        let specs_copy: HashMap<(VenueId, String), InstrumentSpec> = {
            let specs = self.specs.read();
            needed_keys
                .iter()
                .filter_map(|k| specs.get(k).cloned().map(|sp| (k.clone(), sp)))
                .collect()
        };

        // 3. Copy compact depth snapshots briefly and release lock immediately
        let depth_n = obs.cfg.depth_levels_recorded.clamp(3, 25);
        let books_copy: HashMap<(VenueId, String), arb_core::BookDepthSnapshot> = {
            let books = self.books.read();
            needed_keys
                .iter()
                .filter_map(|k| books.get(k).map(|b| (k.clone(), b.depth_snapshot(depth_n))))
                .collect()
        };

        // 4. Copy venue stream status & live reducible positions briefly and release lock immediately
        let (stream_ok_map, live_pos_map): (HashMap<VenueId, bool>, HashMap<(VenueId, String), f64>) = {
            let rm = self.risk.lock();
            let mut sok = HashMap::new();
            let mut lpm = HashMap::new();
            for k in &needed_keys {
                sok.entry(k.0).or_insert_with(|| !rm.is_venue_circuit_open(k.0));
                lpm.insert(k.clone(), rm.position(k.0, &k.1));
            }
            (sok, lpm)
        };

        // 5. Copy FX rate & timestamp briefly and release lock immediately
        let usdt_fx = *self.usdt_usd_rate.lock();
        let fx_ts_us = *self.usdt_usd_rate_ts_us.lock();
        let fill_gap_active = obs.sink.is_fill_gap_active();
        let max_hist_h = obs.cfg.history_hours.iter().copied().max().unwrap_or(72);

        // 6. Lock-free evaluation for each active position
        let mut best_live_intent: Option<LiveBasisExitIntent> = None;
        for pos in &active {
            let (Some(ss), Some(ls)) = (
                specs_copy.get(&(pos.short_venue, pos.symbol.clone())),
                specs_copy.get(&(pos.long_venue, pos.symbol.clone())),
            ) else {
                continue;
            };
            let (Some(sb), Some(lb)) = (
                books_copy.get(&(pos.short_venue, pos.symbol.clone())),
                books_copy.get(&(pos.long_venue, pos.symbol.clone())),
            ) else {
                continue;
            };
            let s_contract = LegContractSpec::linear_1x(pos.short_venue, &pos.symbol);
            let l_contract = LegContractSpec::linear_1x(pos.long_venue, &pos.symbol);
            let maker_choice = if self.cfg.maker_exec_enabled {
                choose_maker_leg(
                    pos.short_venue,
                    pos.long_venue,
                    ss.maker_fee_bps,
                    ss.taker_fee_bps,
                    ls.maker_fee_bps,
                    ls.taker_fee_bps,
                    0.0,
                    0.0,
                )
            } else {
                None
            };
            let (s_fee_bps, l_fee_bps, exec_mode) = match maker_choice {
                Some(true) => (ss.maker_fee_bps, ls.taker_fee_bps, ExecMode::MakerHedge),
                Some(false) => (ss.taker_fee_bps, ls.maker_fee_bps, ExecMode::MakerHedge),
                None => (ss.taker_fee_bps, ls.taker_fee_bps, ExecMode::DualTaker),
            };
            let quote_ctx = PairQuoteContext {
                symbol: &pos.symbol,
                short_spec: ss,
                long_spec: ls,
                short_contract: &s_contract,
                long_contract: &l_contract,
                short_book: sb,
                long_book: lb,
                short_stream_ok: stream_ok_map.get(&pos.short_venue).copied().unwrap_or(true),
                long_stream_ok: stream_ok_map.get(&pos.long_venue).copied().unwrap_or(true),
                usdt_usd_rate: usdt_fx,
                fx_updated_ts_us: fx_ts_us,
                now_us: now,
                book_stale_ms: self.book_stale_ms,
                max_leg_skew_ms: obs.cfg.max_leg_skew_ms,
                fx_stale_ms: obs.cfg.fx_stale_ms,
                short_fee_bps: s_fee_bps,
                long_fee_bps: l_fee_bps,
                fee_source: FeeSource::Estimated,
            };

            let ac = if self.is_equity_symbol(&pos.symbol) {
                AssetClass::UsEquity
            } else {
                AssetClass::Crypto
            };
            let session = SessionBucket::classify(ac, now);
            let group_key = HistoryGroupKey {
                symbol: pos.symbol.to_uppercase(),
                short_venue: pos.short_venue,
                long_venue: pos.long_venue,
                session,
                size_bucket_usd: size_bucket_usd(pos.notional_usd),
            };

            // Sample fixed-grid history when both entry & exit quotes succeed at current size
            if let (Ok(ent_q), Ok(ex_q)) = (
                crate::basis::evaluate_pair_quote(&quote_ctx, QuoteDirection::Entry, pos.qty),
                crate::basis::evaluate_pair_quote(&quote_ctx, QuoteDirection::Exit, pos.qty),
            ) {
                obs.history.lock().record_sample(
                    group_key.clone(),
                    now,
                    ent_q.spread_bps,
                    ex_q.exit_x_bps,
                    max_hist_h,
                );
            }

            let forecast = obs.history.lock().forecast_exit_x(
                &group_key,
                now,
                pos.entry_basis_bps,
                &obs.cfg.history_hours,
                obs.cfg.forecast_minutes,
                obs.cfg.min_history_samples,
            );
            let exec_cost = obs.exec_stats.lock().estimate(
                &pos.symbol,
                pos.short_venue,
                pos.long_venue,
                exec_mode,
            );

            // Split position's live spread APR into conservative per-leg schedules (top-of-hour 1h)
            let short_sched =
                LegFundingSchedule::hourly_top_of_hour(pos.short_venue, pos.last_live_apr_pct, now);
            let long_sched = LegFundingSchedule::hourly_top_of_hour(pos.long_venue, 0.0, now);

            let ledger_sum = obs.ledger.lock().summary(&pos.position_id).cloned();
            let s_live = live_pos_map
                .get(&(pos.short_venue, pos.symbol.clone()))
                .copied()
                .unwrap_or(-pos.qty);
            let l_live = live_pos_map
                .get(&(pos.long_venue, pos.symbol.clone()))
                .copied()
                .unwrap_or(pos.qty);
            let s_red = (-s_live).max(0.0);
            let l_red = l_live.max(0.0);
            let s0_usd = venue_price_to_usd(pos.short_venue, pos.short_entry_px, usdt_fx);
            let l0_usd = venue_price_to_usd(pos.long_venue, pos.long_entry_px, usdt_fx);
            let (unamort_fee, rem_fund, cost_known) = match ledger_sum {
                Some(ref ls_sum) if ls_sum.matched_qty > 1e-9 => (
                    ls_sum.unamortized_open_fee_usd,
                    ls_sum.remaining_net_funding_usd.max(pos.est_cum_funding_usd),
                    ls_sum.status != crate::basis::AccountingStatus::CostBasisUnknown,
                ),
                _ => (
                    pos.notional_usd * (pos.roundtrip_fee_bps * 0.5 / 1e4),
                    pos.est_cum_funding_usd,
                    pos.short_entry_px > 0.0 && pos.long_entry_px > 0.0,
                ),
            };
            let orig_dec = original_exit_map
                .and_then(|m| m.get(&pos.symbol).cloned())
                .unwrap_or_else(|| "hold".to_string());

            let exit_in = ExitPositionInput {
                position_id: pos.position_id.clone(),
                position_version: pos.version.max(1),
                strategy_pos_qty: pos.qty,
                short_reducible_qty: if s_red > 1e-9 { s_red } else { pos.qty },
                long_reducible_qty: if l_red > 1e-9 { l_red } else { pos.qty },
                open_reduce_orders_qty: 0.0,
                s0_usd,
                l0_usd,
                unamortized_open_fee_usd: unamort_fee,
                remaining_net_funding_usd: rem_fund,
                cost_basis_known: cost_known,
                original_decision: orig_dec,
            };

            let mut wt = obs.wait_tracker.lock();
            let res = evaluate_exit_observation(
                &obs.cfg,
                &exit_in,
                &quote_ctx,
                &short_sched,
                &long_sched,
                &forecast,
                &exec_cost,
                0.0,
                fill_gap_active,
                Some(&mut *wt),
            );
            drop(wt);

            obs.record_exit_observation(
                &pos.position_id,
                pos.version.max(1),
                now,
                &res,
                Some(sb),
                Some(lb),
            );

            if obs.cfg.mode.is_exit_live() && original_exit_map.is_none() {
                if let Some(intent) = obs.check_live_exit_intent(
                    &pos.position_id,
                    pos.version.max(1),
                    &pos.symbol,
                    pos.short_venue,
                    pos.long_venue,
                    sb.sequence,
                    lb.sequence,
                    pos.last_live_apr_pct,
                    self.cfg.min_entry_apr_pct,
                    pos.roundtrip_fee_bps,
                    &res.decision,
                    now,
                ) {
                    let replace = best_live_intent
                        .as_ref()
                        .map(|cur| intent.expected_realizable_usd > cur.expected_realizable_usd)
                        .unwrap_or(true);
                    if replace {
                        best_live_intent = Some(intent);
                    }
                }
            }
        }
        best_live_intent
    }

    /// Read-only entry second-score observer called at CandidateRank / PostRiskScale / PreTakerFallback / FirstLegFilled.
    #[allow(clippy::too_many_arguments)]
    fn observe_entry_decision_point(
        &self,
        dp: EntryDecisionPoint,
        q: &CarryCandidateQuote,
        is_topup: bool,
        target_notional_usd: f64,
        funding: Option<&HashMap<(VenueId, String), VenueFundingData>>,
        usdt_fx: f64,
        first_leg_fill: Option<FirstLegFillContext>,
    ) {
        let Some(obs) = &self.basis_observer else {
            return;
        };
        let now = now_us();
        let (Some(ss), Some(ls)) = (
            self.specs.read().get(&(q.short_venue, q.symbol.clone())).cloned(),
            self.specs.read().get(&(q.long_venue, q.symbol.clone())).cloned(),
        ) else {
            return;
        };
        let depth_n = obs.cfg.depth_levels_recorded.clamp(3, 25);
        let (sb_opt, lb_opt) = {
            let books = self.books.read();
            (
                books.get(&(q.short_venue, q.symbol.clone())).map(|b| b.depth_snapshot(depth_n)),
                books.get(&(q.long_venue, q.symbol.clone())).map(|b| b.depth_snapshot(depth_n)),
            )
        };
        let (Some(sb), Some(lb)) = (sb_opt, lb_opt) else {
            return;
        };
        let ref_px = match (sb.bbo(), lb.bbo()) {
            (Some(a), Some(b)) => 0.5 * (a.mid + b.mid),
            _ => return,
        };
        let target_qty = compute_common_qty(target_notional_usd, ref_px, &ss, &ls)
            .unwrap_or_else(|| if ref_px > 0.0 { target_notional_usd / ref_px } else { 0.0 });
        if target_qty <= 1e-12 {
            return;
        }
        let (s_stream_ok, l_stream_ok) = {
            let rm = self.risk.lock();
            (
                !rm.is_venue_circuit_open(q.short_venue),
                !rm.is_venue_circuit_open(q.long_venue),
            )
        };
        let fx_ts_us = *self.usdt_usd_rate_ts_us.lock();
        let s_contract = LegContractSpec::linear_1x(q.short_venue, &q.symbol);
        let l_contract = LegContractSpec::linear_1x(q.long_venue, &q.symbol);
        let (s_fee_bps, l_fee_bps, exec_mode) = match q.maker_leg {
            Some(v) if v == q.short_venue => (ss.maker_fee_bps, ls.taker_fee_bps, ExecMode::MakerHedge),
            Some(v) if v == q.long_venue => (ss.taker_fee_bps, ls.maker_fee_bps, ExecMode::MakerHedge),
            _ => (ss.taker_fee_bps, ls.taker_fee_bps, ExecMode::DualTaker),
        };
        let quote_ctx = PairQuoteContext {
            symbol: &q.symbol,
            short_spec: &ss,
            long_spec: &ls,
            short_contract: &s_contract,
            long_contract: &l_contract,
            short_book: &sb,
            long_book: &lb,
            short_stream_ok: s_stream_ok,
            long_stream_ok: l_stream_ok,
            usdt_usd_rate: usdt_fx,
            fx_updated_ts_us: fx_ts_us,
            now_us: now,
            book_stale_ms: self.book_stale_ms,
            max_leg_skew_ms: obs.cfg.max_leg_skew_ms,
            fx_stale_ms: obs.cfg.fx_stale_ms,
            short_fee_bps: s_fee_bps,
            long_fee_bps: l_fee_bps,
            fee_source: FeeSource::Estimated,
        };
        let session = SessionBucket::classify(q.asset_class, now);
        let group_key = HistoryGroupKey {
            symbol: q.symbol.to_uppercase(),
            short_venue: q.short_venue,
            long_venue: q.long_venue,
            session,
            size_bucket_usd: size_bucket_usd(target_notional_usd),
        };
        let max_hist_h = obs.cfg.history_hours.iter().copied().max().unwrap_or(72);
        if let (Ok(ent_q), Ok(ex_q)) = (
            crate::basis::evaluate_pair_quote(&quote_ctx, QuoteDirection::Entry, target_qty),
            crate::basis::evaluate_pair_quote(&quote_ctx, QuoteDirection::Exit, target_qty),
        ) {
            obs.history.lock().record_sample(
                group_key.clone(),
                now,
                ent_q.spread_bps,
                ex_q.exit_x_bps,
                max_hist_h,
            );
        }
        let forecast = obs.history.lock().forecast_exit_x(
            &group_key,
            now,
            q.entry_basis_bps,
            &obs.cfg.history_hours,
            obs.cfg.forecast_minutes,
            obs.cfg.min_history_samples,
        );
        let exec_cost = obs
            .exec_stats
            .lock()
            .estimate(&q.symbol, q.short_venue, q.long_venue, exec_mode);
        let (s_apr, l_apr) = funding
            .and_then(|fm| {
                Some((
                    fm.get(&(q.short_venue, q.symbol.clone()))?.live_apr_pct,
                    fm.get(&(q.long_venue, q.symbol.clone()))?.live_apr_pct,
                ))
            })
            .unwrap_or((q.live_apr_pct, 0.0));
        let short_sched = LegFundingSchedule::hourly_top_of_hour(q.short_venue, s_apr, now);
        let long_sched = LegFundingSchedule::hourly_top_of_hour(q.long_venue, l_apr, now);

        let res = evaluate_entry_second_score(
            &obs.cfg,
            dp,
            is_topup,
            target_qty,
            q.eligible,
            &q.reason,
            &quote_ctx,
            &short_sched,
            &long_sched,
            &forecast,
            &exec_cost,
            None,
            obs.sink.is_fill_gap_active(),
            first_leg_fill,
        );
        obs.record_entry_observation(None, 0, now, &res, Some(&sb), Some(&lb));
    }

    /// Observe pre-place / pre-requote checks inside `execute_maker_leg` for open entries (§03).
    #[allow(clippy::too_many_arguments)]
    fn observe_maker_open_point(
        &self,
        dp: EntryDecisionPoint,
        symbol: &str,
        v1: VenueId,
        side1: Side,
        v2: VenueId,
        qty: f64,
        usdt_fx: f64,
    ) {
        let Some(obs) = &self.basis_observer else {
            return;
        };
        let (sv, lv) = match side1 {
            Side::Sell => (v1, v2),
            Side::Buy => (v2, v1),
        };
        let now = now_us();
        let (Some(ss), Some(ls)) = (
            self.specs.read().get(&(sv, symbol.to_string())).cloned(),
            self.specs.read().get(&(lv, symbol.to_string())).cloned(),
        ) else {
            return;
        };
        let depth_n = obs.cfg.depth_levels_recorded.clamp(3, 25);
        let (sb_opt, lb_opt) = {
            let books = self.books.read();
            (
                books.get(&(sv, symbol.to_string())).map(|b| b.depth_snapshot(depth_n)),
                books.get(&(lv, symbol.to_string())).map(|b| b.depth_snapshot(depth_n)),
            )
        };
        let (Some(sb), Some(lb)) = (sb_opt, lb_opt) else {
            return;
        };
        let ref_px = match (sb.bbo(), lb.bbo()) {
            (Some(a), Some(b)) => 0.5 * (a.mid + b.mid),
            _ => return,
        };
        let (s_stream_ok, l_stream_ok) = {
            let rm = self.risk.lock();
            (!rm.is_venue_circuit_open(sv), !rm.is_venue_circuit_open(lv))
        };
        let fx_ts_us = *self.usdt_usd_rate_ts_us.lock();
        let s_contract = LegContractSpec::linear_1x(sv, symbol);
        let l_contract = LegContractSpec::linear_1x(lv, symbol);
        let (s_fee_bps, l_fee_bps) = if v1 == sv {
            (ss.maker_fee_bps, ls.taker_fee_bps)
        } else {
            (ss.taker_fee_bps, ls.maker_fee_bps)
        };
        let quote_ctx = PairQuoteContext {
            symbol,
            short_spec: &ss,
            long_spec: &ls,
            short_contract: &s_contract,
            long_contract: &l_contract,
            short_book: &sb,
            long_book: &lb,
            short_stream_ok: s_stream_ok,
            long_stream_ok: l_stream_ok,
            usdt_usd_rate: usdt_fx,
            fx_updated_ts_us: fx_ts_us,
            now_us: now,
            book_stale_ms: self.book_stale_ms,
            max_leg_skew_ms: obs.cfg.max_leg_skew_ms,
            fx_stale_ms: obs.cfg.fx_stale_ms,
            short_fee_bps: s_fee_bps,
            long_fee_bps: l_fee_bps,
            fee_source: FeeSource::Estimated,
        };
        let ac = if self.is_equity_symbol(symbol) {
            AssetClass::UsEquity
        } else {
            AssetClass::Crypto
        };
        let group_key = HistoryGroupKey {
            symbol: symbol.to_uppercase(),
            short_venue: sv,
            long_venue: lv,
            session: SessionBucket::classify(ac, now),
            size_bucket_usd: size_bucket_usd(qty * ref_px),
        };
        let current_entry_bps =
            crate::basis::evaluate_pair_quote(&quote_ctx, QuoteDirection::Entry, qty)
                .map(|q| q.spread_bps)
                .unwrap_or(0.0);
        let forecast = obs.history.lock().forecast_exit_x(
            &group_key,
            now,
            current_entry_bps,
            &obs.cfg.history_hours,
            obs.cfg.forecast_minutes,
            obs.cfg.min_history_samples,
        );
        let exec_cost = obs
            .exec_stats
            .lock()
            .estimate(symbol, sv, lv, ExecMode::MakerHedge);
        let (s_apr, l_apr) = obs
            .lookup_candidate_apr(symbol, sv, lv)
            .or_else(|| {
                self.state
                    .lock()
                    .active_positions
                    .iter()
                    .find(|p| {
                        p.symbol.eq_ignore_ascii_case(symbol)
                            && p.short_venue == sv
                            && p.long_venue == lv
                    })
                    .map(|p| (p.last_live_apr_pct, 0.0))
            })
            .unwrap_or((0.0, 0.0));
        let short_sched = LegFundingSchedule::hourly_top_of_hour(sv, s_apr, now);
        let long_sched = LegFundingSchedule::hourly_top_of_hour(lv, l_apr, now);
        let res = evaluate_entry_second_score(
            &obs.cfg,
            dp,
            false,
            qty,
            true,
            "maker_loop",
            &quote_ctx,
            &short_sched,
            &long_sched,
            &forecast,
            &exec_cost,
            None,
            obs.sink.is_fill_gap_active(),
            None,
        );
        obs.record_entry_observation(None, 0, now, &res, Some(&sb), Some(&lb));
    }

    /// 15-second last-line safety net for untracked single-leg naked positions (e.g., caused by a
    /// cancel-race WS fill drop or crash mid-open). Strictly skips active Carry positions, Mode B
    /// symbols, ignored/excluded venue-symbols, in-flight Maker orders, recent fills (< 90s), and
    /// requires ALL trading venues to have completed a post-boot sync + 3 consecutive 15s checks (45s).
    async fn check_untracked_naked_single_legs(&self) {
        if self.shadow_mode {
            return;
        }
        let now = now_us();
        if now - self.boot_ts_us < 30_000_000 {
            return;
        }
        let trading_venues: Vec<VenueId> = self
            .adapters
            .keys()
            .copied()
            .filter(|&v| v != VenueId::BinanceF)
            .collect();
        if trading_venues.is_empty() {
            return;
        }
        let active_syms: HashSet<String> = self
            .state
            .lock()
            .active_positions
            .iter()
            .map(|p| p.symbol.to_uppercase())
            .collect();
        let maker_busy_sym: Option<String> = self
            .active_maker
            .lock()
            .as_ref()
            .map(|m| m.symbol.to_uppercase());

        // Require every enabled trading venue to have completed a fresh post-boot snapshot
        let all_synced = {
            let rm = self.risk.lock();
            trading_venues.iter().all(|v| {
                rm.accounts
                    .get(v)
                    .map(|a| a.last_sync_us > self.boot_ts_us)
                    .unwrap_or(false)
            })
        };
        if !all_synced {
            return;
        }

        let mut to_flatten: Vec<(String, VenueId, f64, f64)> = Vec::new();
        for sym in &self.candidate_symbols {
            if active_syms.contains(sym)
                || self.excluded_symbols.contains(sym)
                || self.mode_b_symbols.contains(sym)
                || maker_busy_sym.as_deref() == Some(sym.as_str())
            {
                self.naked_orphan_streaks.lock().remove(sym);
                continue;
            }
            let (venue_pos, sym_last_fill, syncs_fresh_after_fill) = {
                let rm = self.risk.lock();
                let lf = rm.symbol_last_fill_ts(sym);
                let fresh = trading_venues.iter().all(|v| {
                    rm.accounts
                        .get(v)
                        .map(|a| a.last_sync_us > lf + 5_000_000)
                        .unwrap_or(false)
                });
                let vp: Vec<(VenueId, f64)> = trading_venues
                    .iter()
                    .copied()
                    .filter(|&v| !self.is_venue_symbol_excluded(v, sym) && !rm.is_ignored_on_venue(v, sym))
                    .map(|v| (v, rm.position(v, sym)))
                    .filter(|&(_, q)| q.abs() > 1e-12)
                    .collect();
                (vp, lf, fresh)
            };
            if venue_pos.is_empty() || now - sym_last_fill < 90_000_000 || !syncs_fresh_after_fill {
                self.naked_orphan_streaks.lock().remove(sym);
                continue;
            }
            let ref_px = {
                let books = self.books.read();
                venue_pos
                    .iter()
                    .find_map(|(v, _)| {
                        books
                            .get(&(*v, sym.clone()))
                            .and_then(|b| b.bbo())
                            .map(|b| b.mid)
                            .filter(|&p| p > 0.0)
                    })
                    .unwrap_or(0.0)
            };
            if let Some((v, signed_qty)) = detect_untracked_naked_single_leg(&venue_pos, ref_px, 15.0)
            {
                let is_short = signed_qty < 0.0;
                let streak = {
                    let mut st = self.naked_orphan_streaks.lock();
                    let entry = st.entry(sym.clone()).or_insert((v, is_short, 0));
                    if entry.0 == v && entry.1 == is_short {
                        entry.2 = entry.2.saturating_add(1);
                    } else {
                        *entry = (v, is_short, 1);
                    }
                    entry.2
                };
                if streak >= 3 {
                    to_flatten.push((sym.clone(), v, signed_qty, ref_px));
                }
            } else {
                self.naked_orphan_streaks.lock().remove(sym);
            }
        }

        for (sym, v, signed_qty, ref_px) in to_flatten {
            let ctx = {
                let adp = self.adapters.get(&v).cloned();
                let spec = self.specs.read().get(&(v, sym.clone())).cloned();
                let bbo = self
                    .books
                    .read()
                    .get(&(v, sym.clone()))
                    .and_then(|b| b.bbo());
                (adp, spec, bbo)
            };
            let (Some(adp), Some(spec), Some(bbo)) = ctx else {
                continue;
            };
            let close_side = if signed_qty < 0.0 {
                Side::Buy
            } else {
                Side::Sell
            };
            let close_qty = spec.floor_qty(signed_qty.abs());
            if close_qty < spec.min_base {
                self.naked_orphan_streaks.lock().remove(&sym);
                continue;
            }
            let notional = close_qty * ref_px;
            warn!(
                "[CARRY-NAKED-ORPHAN-FLATTEN] {} untracked single-leg naked position on {} qty={:+.6} (~${:.2}) confirmed 45s — flattening via reduce-only {} IOC!",
                sym, v, signed_qty, notional, close_side
            );
            if is_lighter_venue(v) {
                adp.sync_nonce_before_hedge().await;
            }
            let slip = (self.cfg.slippage_bps * 2.5) / 1e4;
            let lim = match close_side {
                Side::Buy => spec.round_price(bbo.ask_px * (1.0 + slip), true),
                Side::Sell => spec.round_price(bbo.bid_px * (1.0 - slip), false),
            };
            let res = adp
                .send_taker_ioc(TakerOrderReq {
                    symbol: sym.clone(),
                    side: close_side,
                    qty: close_qty,
                    limit_px: lim,
                    reduce_only: true,
                    client_order_id: self.next_cloid(v),
                    is_hedge_priority: true,
                })
                .await;
            self.record_non_ws_taker_fill(v, &sym, close_side, res.filled_qty);
            warn!(
                "[CARRY-NAKED-ORPHAN-DONE] {} {} {} filled={:.6}/{:.6} err={:?}",
                sym, v, close_side, res.filled_qty, close_qty, res.err
            );
            self.telemetry.notify_telegram_key(
                "arb.carry_delta_heal",
                format!(
                    "🧹 [孤立单腿裸仓自动平仓] {} 在 {} 存在未纳管单腿仓位 {:+.4} (~${:.1})，已自动只减仓平掉 {:.4}/{:.4}",
                    sym, v, signed_qty, notional, res.filled_qty, close_qty
                ),
            );
            self.risk.lock().pause_symbol(&sym, 300);
            self.naked_orphan_streaks.lock().remove(&sym);
        }
    }

    async fn refresh_usdt_usd_rate(&self) -> f64 {
        if let Ok(resp) = self.http.get(BINANCE_USDCUSDT_URL).send().await {
            if let Ok(val) = resp.json::<Value>().await {
                let bid = val
                    .get("bidPrice")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let ask = val
                    .get("askPrice")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                if bid > 0.90 && ask > 0.90 && bid < 1.10 && ask < 1.10 {
                    let mid_usdc_in_usdt = 0.5 * (bid + ask);
                    let rate = (1.0 / mid_usdc_in_usdt).clamp(0.985, 1.015);
                    *self.usdt_usd_rate.lock() = rate;
                    *self.usdt_usd_rate_ts_us.lock() = now_us();
                    return rate;
                }
            }
        }
        *self.usdt_usd_rate.lock()
    }

    async fn step_once(&self) -> anyhow::Result<()> {
        let now = now_us();
        let (live_map, usdt_fx) = tokio::join!(
            self.fetch_bulk_live_funding(),
            self.refresh_usdt_usd_rate()
        );
        if live_map.is_empty() {
            warn!("[CARRY] bulk live funding fetch returned empty — skipping cycle");
            return Ok(());
        }

        // Update Arcus rolling history cache with fresh live rates (tracked candidates/active only!)
        {
            let now_s = now / 1_000_000;
            let cutoff_s = now_s - 72 * 3600;
            let mut st = self.state.lock();
            let active_syms: HashSet<String> = st
                .active_positions
                .iter()
                .map(|p| p.symbol.to_uppercase())
                .collect();
            for ((v, sym), data) in &live_map {
                let tracked_sym = self.candidate_symbols.is_empty()
                    || self.candidate_symbols.contains(sym)
                    || active_syms.contains(sym);
                if !tracked_sym {
                    continue;
                }
                if *v == VenueId::Arcus {
                    let hist = st.arcus_history.entry(sym.clone()).or_default();
                    let push = hist.last().map(|&(t, _)| now_s - t >= 240).unwrap_or(true);
                    if push {
                        hist.push((now_s, data.live_apr_pct));
                    }
                    hist.retain(|&(t, _)| t >= cutoff_s);
                } else if *v == VenueId::Bulk {
                    let hist = st.bulk_history.entry(sym.clone()).or_default();
                    let push = hist.last().map(|&(t, _)| now_s - t >= 240).unwrap_or(true);
                    if push {
                        hist.push((now_s, data.live_apr_pct));
                    }
                    hist.retain(|&(t, _)| t >= cutoff_s);
                } else if *v == VenueId::Ondo {
                    let hist = st.ondo_history.entry(sym.clone()).or_default();
                    let push = hist.last().map(|&(t, _)| now_s - t >= 240).unwrap_or(true);
                    if push {
                        hist.push((now_s, data.live_apr_pct));
                    }
                    hist.retain(|&(t, _)| t >= cutoff_s);
                }
            }
        }
        self.persist_arcus_history();

        // Gather active symbols + promising candidates that need 24h/72h history
        let mut need_hist: HashSet<(VenueId, String)> = HashSet::new();
        {
            let st = self.state.lock();
            for p in &st.active_positions {
                need_hist.insert((p.short_venue, p.symbol.clone()));
                need_hist.insert((p.long_venue, p.symbol.clone()));
            }
        }
        let hist_pre_apr = (self.cfg.min_entry_apr_pct * 0.6).min(15.0);
        for c in &self.cfg.candidates {
            if self.excluded_symbols.contains(&c.symbol.to_uppercase()) {
                continue;
            }
            // Fetch history if ANY pair on this candidate has live spread >= hist_pre_apr
            let mut rates = Vec::new();
            for &v in &c.venues {
                if self.is_venue_symbol_excluded(v, &c.symbol) {
                    continue;
                }
                if let Some(d) = live_map.get(&(v, c.symbol.clone())) {
                    rates.push((v, d.live_apr_pct));
                }
            }
            if rates.len() >= 2 {
                let min_r = rates.iter().map(|x| x.1).fold(f64::INFINITY, f64::min);
                let max_r = rates.iter().map(|x| x.1).fold(f64::NEG_INFINITY, f64::max);
                if max_r - min_r >= hist_pre_apr {
                    for (v, _) in rates {
                        need_hist.insert((v, c.symbol.clone()));
                    }
                }
            }
        }

        // Populate 24h/72h history for needed (venue, symbol) pairs (cached 15 min)
        let enriched = self.enrich_with_history(live_map, &need_hist, now).await;

        // Score ALL eligible venue pairs per candidate (or best ineligible pair for dashboard visibility)
        // so congested pools (e.g. HL/Backpack/Bulk) never starve idle pools (PopDEX/Arcus/Lighter)!
        let mut all_quotes: Vec<CarryCandidateQuote> = Vec::new();
        for c in &self.cfg.candidates {
            if self.excluded_symbols.contains(&c.symbol.to_uppercase()) {
                continue;
            }
            all_quotes.extend(self.all_pairs_for_candidate(c, &enriched, usdt_fx));
        }
        // Rank candidates with dynamic capital-pool balance bonus (favouring idle pools over congested ones)
        let pool_free_map: HashMap<VenueId, f64> = {
            let rm = self.risk.lock();
            [
                VenueId::HlMain,
                VenueId::EntropyIo,
                VenueId::HlXyz,
                VenueId::Arcus,
                VenueId::LighterMain,
                VenueId::LighterRh,
                VenueId::PopDex,
                VenueId::Bulk,
                VenueId::Backpack,
                VenueId::Ondo,
            ]
            .into_iter()
            .filter_map(|v| rm.effective_free_margin_ratio(v).map(|r| (v, r)))
            .collect()
        };
        let eff_rank_score = |q: &CarryCandidateQuote| -> f64 {
            q.score_apr_pct
                + capital_balance_adjustment_apr(
                    pool_free_map.get(&q.short_venue).copied(),
                    pool_free_map.get(&q.long_venue).copied(),
                    self.cfg.capital_balance_bonus_apr,
                )
        };
        all_quotes.sort_by(|a, b| {
            b.eligible
                .cmp(&a.eligible)
                .then_with(|| {
                    eff_rank_score(b)
                        .partial_cmp(&eff_rank_score(a))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        });

        // Read-only basis second-score observation at CandidateRank (top 12 pairs, zero orders/locks)
        // + cache top scanned targets for 60s background history sampling and Maker open APR lookup.
        if let Some(obs) = &self.basis_observer {
            let max_targets = obs.cfg.candidate_history_limit.clamp(1, 50);
            let mut targets: Vec<CandidateSampleTarget> = Vec::with_capacity(max_targets);
            let mut seen_pairs: HashSet<(String, VenueId, VenueId)> = HashSet::new();
            for q in &all_quotes {
                if targets.len() >= max_targets {
                    break;
                }
                let key = (q.symbol.to_uppercase(), q.short_venue, q.long_venue);
                if !seen_pairs.insert(key) {
                    continue;
                }
                let (s_apr, l_apr) = match (
                    enriched.get(&(q.short_venue, q.symbol.clone())),
                    enriched.get(&(q.long_venue, q.symbol.clone())),
                ) {
                    (Some(sd), Some(ld)) => (sd.live_apr_pct, ld.live_apr_pct),
                    _ => (q.live_apr_pct, 0.0),
                };
                targets.push(CandidateSampleTarget {
                    symbol: q.symbol.clone(),
                    asset_class: q.asset_class,
                    short_venue: q.short_venue,
                    long_venue: q.long_venue,
                    target_notional_usd: target_notional_for_quote(&self.cfg, q),
                    short_apr_pct: s_apr,
                    long_apr_pct: l_apr,
                    maker_leg: q.maker_leg,
                });
            }
            obs.update_candidate_targets(targets);
            for q in all_quotes.iter().take(12) {
                let ntl = target_notional_for_quote(&self.cfg, q);
                self.observe_entry_decision_point(
                    EntryDecisionPoint::CandidateRank,
                    q,
                    false,
                    ntl,
                    Some(&enriched),
                    usdt_fx,
                    None,
                );
            }
        }

        // 1. Reconcile active positions against live chain inventory & evaluate exits FIRST!
        self.reconcile_and_process_exits(&enriched, &all_quotes, now, usdt_fx)
            .await;

        // 2. Open new top-ranked eligible Carry positions (or top up partial-fill stubs like OP $24 / VVV $100!)
        //    For any held position whose own `(short_venue, long_venue)` was shadowed in `all_quotes` by an
        //    alternate venue pair (e.g. VVV held on Lighter/Arcus while HL/Arcus ranked +0.4% higher),
        //    score its own held pair directly so eligible stubs can still top up cleanly!
        if !self.shadow_mode && !self.risk.lock().global_halted {
            let mut action_quotes: Vec<CarryCandidateQuote> = all_quotes.clone();
            let held_snapshot: Vec<CarryPosition> = self.state.lock().active_positions.clone();
            for pos in &held_snapshot {
                let already_in_quotes = action_quotes.iter().any(|q| {
                    q.symbol == pos.symbol
                        && q.short_venue == pos.short_venue
                        && q.long_venue == pos.long_venue
                });
                if already_in_quotes {
                    continue;
                }
                let ac = if self.is_equity_symbol(&pos.symbol) {
                    AssetClass::UsEquity
                } else {
                    AssetClass::Crypto
                };
                if let Some(held_q) = self.score_specific_pair(
                    &pos.symbol,
                    ac,
                    pos.short_venue,
                    pos.long_venue,
                    &enriched,
                    usdt_fx,
                ) {
                    if held_q.eligible {
                        action_quotes.push(held_q);
                    }
                }
            }
            // Prioritize undersized dust positions (<35% of target notional, e.g. tiny partial fills)
            // so they top up promptly instead of occupying a slot as $20 dust.
            let is_dust_topup = |q: &CarryCandidateQuote| -> bool {
                held_snapshot.iter().any(|p| {
                    p.symbol == q.symbol
                        && p.short_venue == q.short_venue
                        && p.long_venue == q.long_venue
                        && p.notional_usd < target_notional_for_quote(&self.cfg, q) * 0.35
                })
            };
            action_quotes.sort_by(|a, b| {
                b.eligible
                    .cmp(&a.eligible)
                    .then_with(|| is_dust_topup(b).cmp(&is_dust_topup(a)))
                    .then_with(|| {
                        eff_rank_score(b)
                            .partial_cmp(&eff_rank_score(a))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
            });

            let mut next_entry = tokio::time::Instant::now();
            for q in &action_quotes {
                if !q.eligible || self.is_shutdown() {
                    continue;
                }
                // Skip candidates currently in Maker open-timeout cooldown so persistently unfillable
                // books (e.g. thin/wide quotes timing out 3x in a row) don't starve other eligible pairs.
                let skip_key = (q.symbol.clone(), q.short_venue, q.long_venue);
                let cooled_down = {
                    let mut streaks = self.maker_open_skip_streaks.lock();
                    if let Some(&(st, last_ts)) = streaks.get(&skip_key) {
                        if is_maker_skip_cooled_down(st, last_ts, now_us(), &self.cfg) {
                            true
                        } else if self.cfg.maker_skip_cooldown_streak > 0
                            && st >= self.cfg.maker_skip_cooldown_streak
                        {
                            // Cooldown window expired -> reset streak cleanly for fresh attempts
                            streaks.remove(&skip_key);
                            false
                        } else {
                            false
                        }
                    } else {
                        false
                    }
                };
                if cooled_down {
                    debug!(
                        "[CARRY] skip open {} ({}->{}) — in Maker open-timeout cooldown",
                        q.symbol, q.short_venue, q.long_venue
                    );
                    continue;
                }
                let is_eq =
                    q.asset_class == AssetClass::UsEquity || self.is_equity_symbol(&q.symbol);
                let (crypto_cnt, equity_cnt, existing_same_pair, held_other_pair) = {
                    let st = self.state.lock();
                    let found = st
                        .active_positions
                        .iter()
                        .find(|p| p.symbol == q.symbol)
                        .cloned();
                    let (same, other) = match found {
                        Some(p) if p.short_venue == q.short_venue && p.long_venue == q.long_venue => {
                            (Some(p), false)
                        }
                        Some(_) => (None, true),
                        None => (None, false),
                    };
                    let (cr, eq) = self.entry_slot_counts(&st.active_positions);
                    (cr, eq, same, other)
                };
                if held_other_pair {
                    continue;
                }
                let full_target = target_notional_for_quote(&self.cfg, q);
                let is_topup = existing_same_pair.is_some();
                let mut target_notional = if let Some(ref cur) = existing_same_pair {
                    let min_topup = self.cfg.min_scaled_notional_usd.max(60.0);
                    let deficit = full_target - cur.notional_usd;
                    if cur.notional_usd >= full_target * 0.65 || deficit < min_topup {
                        continue;
                    }
                    deficit
                } else {
                    if self.cfg.max_equity_positions > 0 {
                        if crypto_cnt >= self.cfg.max_active_positions
                            && equity_cnt >= self.cfg.max_equity_positions
                        {
                            continue;
                        }
                        if is_eq && equity_cnt >= self.cfg.max_equity_positions {
                            continue;
                        }
                        if !is_eq && crypto_cnt >= self.cfg.max_active_positions {
                            continue;
                        }
                    } else if crypto_cnt + equity_cnt >= self.cfg.max_active_positions {
                        continue;
                    }
                    full_target
                };

                // For brand-new entries only: never collide with a live Mode B (or manual) inventory lot
                if !is_topup {
                    let ref_px = {
                        let books = self.books.read();
                        books
                            .get(&(q.short_venue, q.symbol.clone()))
                            .and_then(|b| b.bbo())
                            .map(|b| b.mid)
                            .or_else(|| {
                                books
                                    .get(&(q.long_venue, q.symbol.clone()))
                                    .and_then(|b| b.bbo())
                                    .map(|b| b.mid)
                            })
                            .unwrap_or(0.0)
                    };
                    if self.risk.lock().has_any_open_position(&q.symbol, ref_px, 5.0) {
                        debug!(
                            "[CARRY] skip open {} — existing non-carry inventory still open (waiting for unwind)",
                            q.symbol
                        );
                        continue;
                    }
                }
                if next_entry > tokio::time::Instant::now() {
                    tokio::time::sleep_until(next_entry).await;
                }
                let _action = self.action.lock().await;
                if self.is_shutdown() { break; }
                // Revalidate the top-up snapshot after waiting for safety or entry spacing.
                if let Some(cur) = &existing_same_pair {
                    if !self.state.lock().active_positions.iter().any(|p| {
                        p.symbol == cur.symbol && p.opened_ts_us == cur.opened_ts_us
                            && p.last_trade_ts_us == cur.last_trade_ts_us && p.qty == cur.qty
                    }) {
                        continue;
                    }
                }
                // Check risk gate (unified HL + Lighter RH/Main RPM + free margin ratio + post-open safety buffer)
                let lighter_rpm_ok = [q.short_venue, q.long_venue]
                    .into_iter()
                    .filter(|v| matches!(v, VenueId::LighterRh | VenueId::LighterMain))
                    .all(|v| {
                        self.adapters
                            .get(&v)
                            .map(|a| a.rate_limit_hedge_ok())
                            .unwrap_or(true)
                    });
                // Snapshot current per-pool gross & directional notionals so pre-entry checks can
                // guarantee projected post-open cross-margin liq distance stays >= min_liq_distance_pct + 10%!
                let active = self.state.lock().active_positions.clone();
                let (pool_gross_ntl, pool_long_ntl, pool_short_ntl) = {
                    let mut gross: HashMap<VenueId, f64> = HashMap::new();
                    let mut longs: HashMap<VenueId, f64> = HashMap::new();
                    let mut shorts: HashMap<VenueId, f64> = HashMap::new();
                    for p in &active {
                        let sp = canonical_pool_venue(p.short_venue);
                        let lp = canonical_pool_venue(p.long_venue);
                        *gross.entry(sp).or_insert(0.0) += p.notional_usd;
                        *shorts.entry(sp).or_insert(0.0) += p.notional_usd;
                        *gross.entry(lp).or_insert(0.0) += p.notional_usd;
                        *longs.entry(lp).or_insert(0.0) += p.notional_usd;
                    }
                    (gross, longs, shorts)
                };
                // Look up each leg's real effective initial margin rate (e.g. Lighter-RH 50%, HL 33%, CASHCAT 33%+)
                let (short_im_rate, long_im_rate) = {
                    let specs = self.specs.read();
                    let leg_im = |v| {
                        let Some(spec) = specs.get(&(v, q.symbol.clone())) else {
                            return 1.0;
                        };
                        let Some(adapter) = self.adapters.get(&v) else {
                            return 1.0;
                        };
                        let leverage = adapter.opening_leverage(&q.symbol, spec.max_leverage);
                        effective_initial_margin_rate(v, Some(leverage))
                    };
                    (leg_im(q.short_venue), leg_im(q.long_venue))
                };
                let existing_usd = existing_same_pair.as_ref().map_or(0.0, |p| p.notional_usd);
                let collateral_cap = |rm: &RiskManager| {
                    let shared = canonical_pool_venue(q.short_venue) == canonical_pool_venue(q.long_venue);
                    let mut cap = f64::INFINITY;
                    for (v, im) in [(q.short_venue, short_im_rate), (q.long_venue, long_im_rate)] {
                        let pool = canonical_pool_venue(v);
                        let mut largest_other = 0.0_f64;
                        for p in &active {
                            if p.symbol != q.symbol && [p.short_venue, p.long_venue].into_iter().any(|leg| {
                                canonical_pool_venue(leg) == pool && rm.liq_price(leg, &p.symbol).is_none()
                            }) {
                                largest_other = largest_other.max(p.notional_usd.max(10.0));
                            }
                        }
                        let pool_im = if shared { short_im_rate + long_im_rate } else { im };
                        cap = cap.min(incremental_collateral_cap(
                            rm.effective_free_collateral(v).unwrap_or(0.0),
                            pool_im,
                            existing_usd,
                            largest_other,
                            self.cfg.min_liq_distance_pct,
                        ));
                    }
                    cap
                };
                let check_liq_pair = |rm: &RiskManager, ntl: f64, cap: f64| -> Result<(), &'static str> {
                    if ntl > cap {
                        return Err("low_post_open_liq_headroom");
                    }
                    for (v, is_short, im_r) in [
                        (q.short_venue, true, short_im_rate),
                        (q.long_venue, false, long_im_rate),
                    ] {
                        let pk = canonical_pool_venue(v);
                        let eq = rm.effective_equity_usd(v).unwrap_or(0.0);
                        let free = rm.effective_free_collateral(v).unwrap_or(0.0);
                        let g = pool_gross_ntl.get(&pk).copied().unwrap_or(0.0);
                        let same = if is_short {
                            pool_short_ntl.get(&pk).copied().unwrap_or(0.0)
                        } else {
                            pool_long_ntl.get(&pk).copied().unwrap_or(0.0)
                        };
                        check_post_open_liq_headroom_with_imr(
                            v,
                            eq,
                            free,
                            g,
                            same,
                            ntl,
                            self.cfg.min_liq_distance_pct,
                            im_r,
                        )?;
                    }
                    Ok(())
                };
                let max_liq_pair_ntl = |rm: &RiskManager, desired: f64, min_ntl: f64| -> f64 {
                    let mut cap = desired;
                    for (v, is_short, im_r) in [
                        (q.short_venue, true, short_im_rate),
                        (q.long_venue, false, long_im_rate),
                    ] {
                        let pk = canonical_pool_venue(v);
                        let eq = rm.effective_equity_usd(v).unwrap_or(0.0);
                        let free = rm.effective_free_collateral(v).unwrap_or(0.0);
                        let g = pool_gross_ntl.get(&pk).copied().unwrap_or(0.0);
                        let same = if is_short {
                            pool_short_ntl.get(&pk).copied().unwrap_or(0.0)
                        } else {
                            pool_long_ntl.get(&pk).copied().unwrap_or(0.0)
                        };
                        let leg_cap = max_notional_for_liq_headroom_with_imr(
                            v,
                            eq,
                            free,
                            g,
                            same,
                            cap,
                            min_ntl,
                            self.cfg.min_liq_distance_pct,
                            im_r,
                        );
                        cap = cap.min(leg_cap);
                    }
                    cap
                };
                let gate = {
                    let rm = self.risk.lock();
                    let cap = collateral_cap(&rm);
                    if is_topup && target_notional > cap {
                        info!(
                            "[CARRY-TOPUP-LIMIT] {} ({} S / {} L) existing=${:.2} requested=${:.2} collateral_cap=${:.2}",
                            q.symbol, q.short_venue, q.long_venue, existing_usd, target_notional, cap
                        );
                    }
                    let base_gate = rm
                        .can_open_carry_with_imr(
                            q.short_venue,
                            q.long_venue,
                            &q.symbol,
                            target_notional,
                            lighter_rpm_ok,
                            short_im_rate,
                            long_im_rate,
                        )
                        .and_then(|()| check_liq_pair(&rm, target_notional, cap));
                    match base_gate {
                        Ok(()) => Ok(()),
                        Err(
                            why
                            @ ("low_free_collateral"
                            | "low_post_open_free_margin"
                            | "low_post_open_liq_headroom"
                            | "low_post_open_bulk_liq_dist"
                            | "low_post_open_directional_liq_dist"),
                        ) if self.cfg.min_scaled_notional_usd > 0.0 => {
                            let scaled_margin = rm.max_safe_carry_notional_with_imr(
                                q.short_venue,
                                q.long_venue,
                                target_notional,
                                self.cfg.min_scaled_notional_usd,
                                short_im_rate,
                                long_im_rate,
                            );
                            let scaled = max_liq_pair_ntl(
                                &rm,
                                scaled_margin.min(cap),
                                self.cfg.min_scaled_notional_usd,
                            );
                            if scaled >= self.cfg.min_scaled_notional_usd {
                                target_notional = scaled;
                                rm.can_open_carry_with_imr(
                                    q.short_venue,
                                    q.long_venue,
                                    &q.symbol,
                                    target_notional,
                                    lighter_rpm_ok,
                                    short_im_rate,
                                    long_im_rate,
                                )
                                .and_then(|()| check_liq_pair(&rm, target_notional, cap))
                            } else {
                                Err(why)
                            }
                        }
                        Err(why) => Err(why),
                    }
                };
                if let Err(why) = gate {
                    debug!(
                        "[CARRY] skip open {} ({}->{}) ntl=${:.0} risk={}",
                        q.symbol, q.short_venue, q.long_venue, target_notional, why
                    );
                    continue;
                }

                // Read-only basis second-score re-check at ACTUAL risk-scaled notional (§03)
                if self.basis_observer.is_some() {
                    self.observe_entry_decision_point(
                        EntryDecisionPoint::PostRiskScale,
                        q,
                        is_topup,
                        target_notional,
                        Some(&enriched),
                        usdt_fx,
                        None,
                    );
                }

                if self.open_carry_position(q, target_notional).await {
                    next_entry = tokio::time::Instant::now() + Duration::from_secs(self.cfg.entry_spacing_sec);
                }
            }
        }

        // 3. Recompute portfolio KPIs & persist `logs/carry_state.json` (dedup top_candidates per symbol for clean UI)
        let mut seen_top_syms: HashSet<String> = HashSet::new();
        let top_dedup: Vec<CarryCandidateQuote> = all_quotes
            .iter()
            .filter(|q| seen_top_syms.insert(q.symbol.clone()))
            .cloned()
            .collect();
        let _action = self.action.lock().await;
        self.refresh_kpis_and_persist(&top_dedup, now_us(), usdt_fx);
        Ok(())
    }

    async fn fetch_bulk_live_funding(&self) -> HashMap<(VenueId, String), VenueFundingData> {
        let mut out: HashMap<(VenueId, String), VenueFundingData> = HashMap::new();
        let need_hl = self.adapters.contains_key(&VenueId::HlMain);
        let need_io = self.adapters.contains_key(&VenueId::EntropyIo);
        let need_xyz = self.adapters.contains_key(&VenueId::HlXyz);
        let need_lrh = self.adapters.contains_key(&VenueId::LighterRh);
        let need_lm = self.adapters.contains_key(&VenueId::LighterMain);
        let need_arc = self.adapters.contains_key(&VenueId::Arcus);
        let need_pd = self.adapters.contains_key(&VenueId::PopDex);
        let need_blk = self.adapters.contains_key(&VenueId::Bulk);
        let need_bp = self.adapters.contains_key(&VenueId::Backpack);
        let need_on = self.adapters.contains_key(&VenueId::Ondo);

        let f_hl = async {
            if !need_hl {
                return None;
            }
            self.http
                .post(format!("{HL_API_URL}/info"))
                .json(&json!({"type": "metaAndAssetCtxs"}))
                .send()
                .await
                .ok()?
                .json::<Value>()
                .await
                .ok()
        };
        let f_io = async {
            if !need_io {
                return None;
            }
            self.http
                .post(format!("{HL_API_URL}/info"))
                .json(&json!({"type": "metaAndAssetCtxs", "dex": "io"}))
                .send()
                .await
                .ok()?
                .json::<Value>()
                .await
                .ok()
        };
        let f_xyz = async {
            if !need_xyz {
                return None;
            }
            self.http
                .post(format!("{HL_API_URL}/info"))
                .json(&json!({"type": "metaAndAssetCtxs", "dex": "xyz"}))
                .send()
                .await
                .ok()?
                .json::<Value>()
                .await
                .ok()
        };
        let f_lrh = async {
            if !need_lrh {
                return None;
            }
            self.http
                .get(format!("{LIGHTER_RH_REST_URL}/api/v1/funding-rates"))
                .send()
                .await
                .ok()?
                .json::<Value>()
                .await
                .ok()
        };
        let f_lm = async {
            if !need_lm {
                return None;
            }
            self.http
                .get(format!("{LIGHTER_MAIN_REST_URL}/api/v1/funding-rates"))
                .send()
                .await
                .ok()?
                .json::<Value>()
                .await
                .ok()
        };
        let f_arc = async {
            if !need_arc {
                return None;
            }
            self.http
                .get(format!("{ARCUS_REST_URL}/v1/markets"))
                .send()
                .await
                .ok()?
                .json::<Value>()
                .await
                .ok()
        };

        let f_pd = async {
            if !need_pd {
                return None;
            }
            fetch_popdex_all_tickers(&self.http).await.ok()
        };

        let bulk_natives: Vec<String> = if need_blk {
            self.specs
                .read()
                .iter()
                .filter(|((v, _), _)| *v == VenueId::Bulk)
                .map(|(_, sp)| sp.venue_symbol.clone())
                .collect()
        } else {
            Vec::new()
        };
        let f_blk = async {
            if bulk_natives.is_empty() {
                return Vec::new();
            }
            let futs: Vec<_> = bulk_natives
                .iter()
                .map(|native| fetch_bulk_ticker(&self.http, native))
                .collect();
            futures_util::future::join_all(futs)
                .await
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
        };

        let f_bp = async {
            if !need_bp {
                return None;
            }
            fetch_backpack_live_funding(&self.http).await.ok()
        };

        let ondo_natives: Vec<String> = if need_on {
            self.specs
                .read()
                .iter()
                .filter(|((v, _), _)| *v == VenueId::Ondo)
                .map(|(_, sp)| sp.venue_symbol.clone())
                .collect()
        } else {
            Vec::new()
        };
        let f_on = async {
            if ondo_natives.is_empty() {
                return Vec::new();
            }
            let mut samples = Vec::with_capacity(ondo_natives.len());
            for chunk in ondo_natives.chunks(12) {
                let futs: Vec<_> = chunk
                    .iter()
                    .map(|native| fetch_ondo_funding_rate(&self.http, native))
                    .collect();
                samples.extend(futures_util::future::join_all(futs).await.into_iter().flatten());
            }
            samples
        };

        let (r_hl, r_io, r_xyz, r_lrh, r_lm, r_arc, r_pd, r_blk, r_bp, r_on) =
            tokio::join!(f_hl, f_io, f_xyz, f_lrh, f_lm, f_arc, f_pd, f_blk, f_bp, f_on);

        // Parse HL Main
        if let Some(arr) = r_hl.as_ref().and_then(|v| v.as_array()) {
            if arr.len() >= 2 {
                if let (Some(uni), Some(ctxs)) = (
                    arr[0].get("universe").and_then(|u| u.as_array()),
                    arr[1].as_array(),
                ) {
                    for (a, c) in uni.iter().zip(ctxs.iter()) {
                        if a.get("isDelisted").and_then(|x| x.as_bool()).unwrap_or(false) {
                            continue;
                        }
                        let sym = a.get("name").and_then(|x| x.as_str()).unwrap_or("").to_uppercase();
                        let fr = c
                            .get("funding")
                            .and_then(|x| x.as_str())
                            .and_then(|s| s.parse::<f64>().ok());
                        let vol = c
                            .get("dayNtlVlm")
                            .and_then(|x| x.as_str())
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or(0.0);
                        if let Some(hourly) = fr {
                            let apr = hourly * HOURS_PER_YEAR * 100.0;
                            out.insert(
                                (VenueId::HlMain, sym),
                                VenueFundingData {
                                    live_apr_pct: apr,
                                    avg24_apr_pct: apr,
                                    avg72_apr_pct: apr,
                                    vol_24h_usd: Some(vol),
                                    has_hist: false,
                                },
                            );
                        }
                    }
                }
            }
        }

        // Parse Entropy hl:io & Trade.xyz hl:xyz
        for (vid, resp) in [(VenueId::EntropyIo, &r_io), (VenueId::HlXyz, &r_xyz)] {
            if let Some(arr) = resp.as_ref().and_then(|v| v.as_array()) {
                if arr.len() >= 2 {
                    if let (Some(uni), Some(ctxs)) = (
                        arr[0].get("universe").and_then(|u| u.as_array()),
                        arr[1].as_array(),
                    ) {
                        for (a, c) in uni.iter().zip(ctxs.iter()) {
                            if a.get("isDelisted").and_then(|x| x.as_bool()).unwrap_or(false) {
                                continue;
                            }
                            let raw = a.get("name").and_then(|x| x.as_str()).unwrap_or("");
                            let sym = raw.split(':').last().unwrap_or(raw).to_uppercase();
                            let fr = c
                                .get("funding")
                                .and_then(|x| x.as_str())
                                .and_then(|s| s.parse::<f64>().ok());
                            let vol = c
                                .get("dayNtlVlm")
                                .and_then(|x| x.as_str())
                                .and_then(|s| s.parse::<f64>().ok())
                                .unwrap_or(0.0);
                            if let Some(hourly) = fr {
                                let apr = hourly * HOURS_PER_YEAR * 100.0;
                                out.insert(
                                    (vid, sym),
                                    VenueFundingData {
                                        live_apr_pct: apr,
                                        avg24_apr_pct: apr,
                                        avg72_apr_pct: apr,
                                        vol_24h_usd: Some(vol),
                                        has_hist: false,
                                    },
                                );
                            }
                        }
                    }
                }
            }
        }

        // Parse Lighter-RH & Lighter-Mainnet (/api/v1/funding-rates reports 8-hour rate!)
        for (vid, resp) in [(VenueId::LighterRh, &r_lrh), (VenueId::LighterMain, &r_lm)] {
            if let Some(list) = resp
                .as_ref()
                .and_then(|v| v.get("funding_rates"))
                .and_then(|x| x.as_array())
            {
                let mut venue_to_canon: HashMap<String, String> = HashMap::new();
                for ((v, sym), sp) in self.specs.read().iter() {
                    if *v == vid {
                        venue_to_canon.insert(sp.venue_symbol.to_uppercase(), sym.clone());
                    }
                }
                for item in list {
                    if item.get("exchange").and_then(|x| x.as_str()) != Some("lighter") {
                        continue;
                    }
                    let raw_sym = item
                        .get("symbol")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_uppercase();
                    if raw_sym.is_empty() || raw_sym.contains('/') {
                        continue;
                    }
                    let sym = venue_to_canon
                        .get(&raw_sym)
                        .cloned()
                        .unwrap_or_else(|| lighter_canonical_symbol(&raw_sym));
                    let rate_8h = item
                        .get("rate")
                        .and_then(|x| {
                            x.as_f64()
                                .or_else(|| x.as_str().and_then(|s| s.parse::<f64>().ok()))
                        })
                        .unwrap_or(0.0);
                    let apr = (rate_8h / 8.0) * HOURS_PER_YEAR * 100.0;
                    out.insert(
                        (vid, sym),
                        VenueFundingData {
                            live_apr_pct: apr,
                            avg24_apr_pct: apr,
                            avg72_apr_pct: apr,
                            vol_24h_usd: None,
                            has_hist: false,
                        },
                    );
                }
            }
        }

        // Parse Arcus (/v1/markets: fundingRate = current 1h, nextFundingRate = next 1h)
        if let Some(val) = r_arc.as_ref() {
            let list = val
                .as_array()
                .or_else(|| val.get("data").and_then(|x| x.as_array()))
                .or_else(|| val.get("markets").and_then(|x| x.as_array()));
            if let Some(arr) = list {
                for m in arr {
                    let st = m.get("status").and_then(|x| x.as_str()).unwrap_or("");
                    if !st.eq_ignore_ascii_case("ONLINE") {
                        continue;
                    }
                    let sym = m
                        .get("baseAsset")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_uppercase();
                    if sym.is_empty() {
                        continue;
                    }
                    let parse_f = |k: &str| -> Option<f64> {
                        m.get(k).and_then(|x| {
                            x.as_f64()
                                .or_else(|| x.as_str().and_then(|s| s.parse::<f64>().ok()))
                        })
                    };
                    let cur_fr = parse_f("fundingRate");
                    let nxt_fr = parse_f("nextFundingRate");
                    let live_hr = nxt_fr.or(cur_fr);
                    let settled_hr = cur_fr.or(nxt_fr);
                    let vol = parse_f("volume24hNotional").unwrap_or(0.0);
                    if let (Some(l_hr), Some(s_hr)) = (live_hr, settled_hr) {
                        let live_apr = l_hr * HOURS_PER_YEAR * 100.0;
                        let blended = 0.5 * (l_hr + s_hr) * HOURS_PER_YEAR * 100.0;
                        out.insert(
                            (VenueId::Arcus, sym),
                            VenueFundingData {
                                live_apr_pct: live_apr,
                                avg24_apr_pct: blended,
                                avg72_apr_pct: blended,
                                vol_24h_usd: Some(vol),
                                has_hist: true,
                            },
                        );
                    }
                }
            }
        }

        // Parse PopDEX (/api/v1/market/tickers: 1h fundingRate + turnover24h)
        if let Some(tickers) = r_pd {
            let mut venue_to_canon: HashMap<String, String> = HashMap::new();
            for ((v, sym), sp) in self.specs.read().iter() {
                if *v == VenueId::PopDex {
                    venue_to_canon.insert(sp.venue_symbol.to_uppercase(), sym.clone());
                }
            }
            for t in tickers {
                let canon = venue_to_canon
                    .get(&t.symbol)
                    .cloned()
                    .unwrap_or_else(|| {
                        t.symbol
                            .trim_end_matches("USDT")
                            .trim_end_matches("USDC")
                            .to_string()
                    });
                if canon.is_empty() {
                    continue;
                }
                let apr = t.funding_rate_1h * HOURS_PER_YEAR * 100.0;
                out.insert(
                    (VenueId::PopDex, canon),
                    VenueFundingData {
                        live_apr_pct: apr,
                        avg24_apr_pct: apr,
                        avg72_apr_pct: apr,
                        vol_24h_usd: Some(t.turnover_24h),
                        has_hist: false,
                    },
                );
            }
        }

        // Parse Bulk (/api/v1/ticker/{native}: 1h fundingRate + quoteVolume)
        for t in r_blk {
            if t.canonical_symbol.is_empty() {
                continue;
            }
            let apr = t.funding_rate_1h * HOURS_PER_YEAR * 100.0;
            out.insert(
                (VenueId::Bulk, t.canonical_symbol),
                VenueFundingData {
                    live_apr_pct: apr,
                    avg24_apr_pct: apr,
                    avg72_apr_pct: apr,
                    vol_24h_usd: Some(t.quote_volume_24h),
                    has_hist: true,
                },
            );
        }

        // Parse Backpack (/api/v1/markPrices + /api/v1/tickers: 1h fundingRate + quoteVolume)
        if let Some(rows) = r_bp {
            let mut venue_to_canon: HashMap<String, String> = HashMap::new();
            for ((v, sym), sp) in self.specs.read().iter() {
                if *v == VenueId::Backpack {
                    venue_to_canon.insert(sp.venue_symbol.to_uppercase(), sym.clone());
                }
            }
            for r in rows {
                let canon = venue_to_canon
                    .get(&r.native_symbol.to_uppercase())
                    .cloned()
                    .unwrap_or(r.canonical_symbol);
                if canon.is_empty() {
                    continue;
                }
                let apr = r.funding_rate_1h * HOURS_PER_YEAR * 100.0;
                out.insert(
                    (VenueId::Backpack, canon),
                    VenueFundingData {
                        live_apr_pct: apr,
                        avg24_apr_pct: apr,
                        avg72_apr_pct: apr,
                        vol_24h_usd: Some(r.quote_volume_24h),
                        has_hist: false,
                    },
                );
            }
        }

        // Parse Ondo (/v1/perps/funding_rates?market={native}: 1h funding rate)
        for s in r_on {
            if s.canonical_symbol.is_empty() {
                continue;
            }
            let apr = s.funding_rate_1h * HOURS_PER_YEAR * 100.0;
            out.insert(
                (VenueId::Ondo, s.canonical_symbol),
                VenueFundingData {
                    live_apr_pct: apr,
                    avg24_apr_pct: apr,
                    avg72_apr_pct: apr,
                    vol_24h_usd: None,
                    has_hist: true,
                },
            );
        }

        out
    }

    async fn enrich_with_history(
        &self,
        mut map: HashMap<(VenueId, String), VenueFundingData>,
        needed: &HashSet<(VenueId, String)>,
        now: i64,
    ) -> HashMap<(VenueId, String), VenueFundingData> {
        // First apply Arcus, Bulk & Ondo persisted rolling histories
        {
            let now_s = now / 1_000_000;
            let st = self.state.lock();
            for ((v, sym), data) in map.iter_mut() {
                let hist_opt = match *v {
                    VenueId::Arcus => st.arcus_history.get(sym),
                    VenueId::Bulk => st.bulk_history.get(sym),
                    VenueId::Ondo => st.ondo_history.get(sym),
                    _ => None,
                };
                if let Some(pts) = hist_opt {
                    if pts.len() >= 3 {
                        let cut24 = now_s - 24 * 3600;
                        let v24: Vec<f64> =
                            pts.iter().filter(|&&(t, _)| t >= cut24).map(|x| x.1).collect();
                        let v72: Vec<f64> = pts.iter().map(|x| x.1).collect();
                        if !v24.is_empty() {
                            data.avg24_apr_pct = v24.iter().sum::<f64>() / v24.len() as f64;
                        }
                        if !v72.is_empty() {
                            data.avg72_apr_pct = v72.iter().sum::<f64>() / v72.len() as f64;
                        }
                        data.has_hist = true;
                    }
                }
            }
        }

        // Fetch HL Main, EntropyIo, Lighter, PopDEX, and Backpack 72h histories if stale/missing in cache
        let mut to_fetch = Vec::new();
        {
            let cache = self.hist_cache.lock();
            for key in needed {
                if matches!(key.0, VenueId::Arcus | VenueId::Bulk | VenueId::Ondo) {
                    continue;
                }
                if let Some(ent) = cache.get(key) {
                    if now - ent.fetched_ts_us < HIST_CACHE_TTL_US {
                        if let Some(d) = map.get_mut(key) {
                            d.avg24_apr_pct = ent.avg24_apr_pct;
                            d.avg72_apr_pct = ent.avg72_apr_pct;
                            d.has_hist = true;
                        }
                        continue;
                    }
                }
                to_fetch.push(key.clone());
            }
        }

        let start_ms_72h = now_ms() - 72 * 3600 * 1000;
        let now_s = now / 1_000_000;
        let start_s_72h = now_s - 72 * 3600;

        for (venue, sym) in to_fetch {
            let spec = self.specs.read().get(&(venue, sym.clone())).cloned();
            let fetched: Option<(f64, f64)> = match venue {
                VenueId::HlMain | VenueId::EntropyIo | VenueId::HlXyz => {
                    let coin = spec
                        .as_ref()
                        .map(|s| s.venue_symbol.clone())
                        .unwrap_or_else(|| match venue {
                            VenueId::EntropyIo => format!("io:{sym}"),
                            VenueId::HlXyz => format!("xyz:{sym}"),
                            _ => sym.clone(),
                        });
                    self.fetch_hl_history(&coin, start_ms_72h).await
                }
                VenueId::LighterRh | VenueId::LighterMain => {
                    if let Some(sp) = spec {
                        let base_url = if venue == VenueId::LighterMain {
                            LIGHTER_MAIN_REST_URL
                        } else {
                            LIGHTER_RH_REST_URL
                        };
                        self.fetch_lighter_history(base_url, sp.market_id, start_s_72h, now_s)
                            .await
                    } else {
                        None
                    }
                }
                VenueId::PopDex => {
                    let venue_sym = spec
                        .as_ref()
                        .map(|s| s.venue_symbol.clone())
                        .unwrap_or_else(|| format!("{sym}USDT"));
                    match fetch_popdex_funding_history(&self.http, &venue_sym, 72).await {
                        Ok(rates) if !rates.is_empty() => {
                            let n24 = rates.len().min(24);
                            let avg24 = (rates[..n24].iter().sum::<f64>() / n24 as f64)
                                * HOURS_PER_YEAR
                                * 100.0;
                            let avg72 = (rates.iter().sum::<f64>() / rates.len() as f64)
                                * HOURS_PER_YEAR
                                * 100.0;
                            Some((avg24, avg72))
                        }
                        _ => None,
                    }
                }
                VenueId::Backpack => {
                    let venue_sym = spec
                        .as_ref()
                        .map(|s| s.venue_symbol.clone())
                        .unwrap_or_else(|| format!("{sym}_USDC_PERP"));
                    match fetch_backpack_funding_history(&self.http, &venue_sym, 72).await {
                        Ok(rates) if !rates.is_empty() => {
                            let n24 = rates.len().min(24);
                            let avg24 = (rates[..n24].iter().sum::<f64>() / n24 as f64)
                                * HOURS_PER_YEAR
                                * 100.0;
                            let avg72 = (rates.iter().sum::<f64>() / rates.len() as f64)
                                * HOURS_PER_YEAR
                                * 100.0;
                            Some((avg24, avg72))
                        }
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some((a24, a72)) = fetched {
                self.hist_cache.lock().insert(
                    (venue, sym.clone()),
                    HistCacheEntry {
                        avg24_apr_pct: a24,
                        avg72_apr_pct: a72,
                        fetched_ts_us: now,
                    },
                );
                if let Some(d) = map.get_mut(&(venue, sym)) {
                    d.avg24_apr_pct = a24;
                    d.avg72_apr_pct = a72;
                    d.has_hist = true;
                }
            }
        }

        map
    }

    async fn fetch_hl_history(&self, coin: &str, start_ms: i64) -> Option<(f64, f64)> {
        let resp = self
            .http
            .post(format!("{HL_API_URL}/info"))
            .json(&json!({
                "type": "fundingHistory",
                "coin": coin,
                "startTime": start_ms
            }))
            .send()
            .await
            .ok()?
            .json::<Value>()
            .await
            .ok()?;
        let arr = resp.as_array()?;
        if arr.is_empty() {
            return None;
        }
        let vals: Vec<f64> = arr
            .iter()
            .filter_map(|p| {
                p.get("fundingRate")
                    .and_then(|x| x.as_str())
                    .and_then(|s| s.parse::<f64>().ok())
                    .map(|r| r * HOURS_PER_YEAR * 100.0)
            })
            .collect();
        if vals.is_empty() {
            return None;
        }
        let avg72 = vals.iter().sum::<f64>() / vals.len() as f64;
        let tail = if vals.len() > 24 {
            &vals[vals.len() - 24..]
        } else {
            &vals[..]
        };
        let avg24 = tail.iter().sum::<f64>() / tail.len() as f64;
        Some((avg24, avg72))
    }

    async fn fetch_lighter_history(
        &self,
        rest_url: &str,
        market_id: i64,
        start_s: i64,
        end_s: i64,
    ) -> Option<(f64, f64)> {
        let url = format!(
            "{rest_url}/api/v1/fundings?market_id={market_id}&resolution=1h&start_timestamp={start_s}&end_timestamp={end_s}&count_back=72"
        );
        let resp = self
            .http
            .get(url)
            .send()
            .await
            .ok()?
            .json::<Value>()
            .await
            .ok()?;
        let arr = resp.get("fundings").and_then(|x| x.as_array())?;
        if arr.is_empty() {
            return None;
        }
        let vals: Vec<f64> = arr
            .iter()
            .filter_map(|p| {
                let raw = p
                    .get("rate")
                    .and_then(|x| {
                        x.as_f64()
                            .or_else(|| x.as_str().and_then(|s| s.parse::<f64>().ok()))
                    })?;
                let frac = raw.abs() / 100.0;
                let signed = if p.get("direction").and_then(|x| x.as_str()) == Some("short") {
                    -frac
                } else {
                    frac
                };
                Some(signed * HOURS_PER_YEAR * 100.0)
            })
            .collect();
        if vals.is_empty() {
            return None;
        }
        let avg72 = vals.iter().sum::<f64>() / vals.len() as f64;
        let tail = if vals.len() > 24 {
            &vals[vals.len() - 24..]
        } else {
            &vals[..]
        };
        let avg24 = tail.iter().sum::<f64>() / tail.len() as f64;
        Some((avg24, avg72))
    }

    fn score_specific_pair(
        &self,
        symbol: &str,
        asset_class: AssetClass,
        sv: VenueId,
        lv: VenueId,
        funding: &HashMap<(VenueId, String), VenueFundingData>,
        usdt_usd_rate: f64,
    ) -> Option<CarryCandidateQuote> {
        if sv == lv
            || self.is_venue_symbol_excluded(sv, symbol)
            || self.is_venue_symbol_excluded(lv, symbol)
        {
            return None;
        }
        if matches!(
            (sv, lv),
            (VenueId::LighterMain, VenueId::LighterRh) | (VenueId::LighterRh, VenueId::LighterMain)
        ) {
            return None;
        }
        if !self.adapters.contains_key(&sv) || !self.adapters.contains_key(&lv) {
            return None;
        }
        let sf = funding.get(&(sv, symbol.to_string()))?;
        let lf = funding.get(&(lv, symbol.to_string()))?;
        // IMPORTANT (deadlock prevention): NEVER hold `specs`, `books`, and `risk` locks simultaneously!
        // `parking_lot::RwLock` is write-preferring; holding `books.read()` while acquiring `risk.lock()`
        // deadlocks against any `risk.lock() -> books.read()` path + concurrent WS `books.write()`.
        let (s_maker_fee, s_taker_fee, l_maker_fee, l_taker_fee) = {
            let specs = self.specs.read();
            let ss = specs.get(&(sv, symbol.to_string()))?;
            let ls = specs.get(&(lv, symbol.to_string()))?;
            (ss.maker_fee_bps, ss.taker_fee_bps, ls.maker_fee_bps, ls.taker_fee_bps)
        };
        let est_ntl = target_notional_for_apr(
            &self.cfg,
            0.5 * ((sf.live_apr_pct - lf.live_apr_pct)
                + (0.65 * (sf.avg24_apr_pct - lf.avg24_apr_pct)
                    + 0.35 * (sf.avg72_apr_pct - lf.avg72_apr_pct))),
            0.65 * (sf.avg24_apr_pct - lf.avg24_apr_pct)
                + 0.35 * (sf.avg72_apr_pct - lf.avg72_apr_pct),
        );
        let (sbbo, lbbo, s_depth, l_depth, s_vwap_raw, s_impact_bps, l_vwap_raw, l_impact_bps) = {
            let books = self.books.read();
            let sb = books
                .get(&(sv, symbol.to_string()))
                .filter(|b| b.is_fresh(self.book_stale_ms))?;
            let lb = books
                .get(&(lv, symbol.to_string()))
                .filter(|b| b.is_fresh(self.book_stale_ms))?;
            let sbbo = sb.bbo()?;
            let lbbo = lb.bbo()?;
            // Top-3 L2 depth and real L2 VWAP Taker sweep impact on both legs (prevents thin-book Taker sweeps!)
            let s_depth = sb.top_bid_depth_usd(3);
            let l_depth = lb.top_ask_depth_usd(3);
            let (s_vwap_raw, s_impact_bps) = sb
                .estimate_taker_vwap(Side::Sell, est_ntl)
                .unwrap_or((sbbo.bid_px, 25.0));
            let (l_vwap_raw, l_impact_bps) = lb
                .estimate_taker_vwap(Side::Buy, est_ntl)
                .unwrap_or((lbbo.ask_px, 25.0));
            (sbbo, lbbo, s_depth, l_depth, s_vwap_raw, s_impact_bps, l_vwap_raw, l_impact_bps)
        };

        let short_bid_usd = venue_price_to_usd(sv, s_vwap_raw, usdt_usd_rate);
        let short_ask_usd = venue_price_to_usd(sv, sbbo.ask_px, usdt_usd_rate);
        let long_bid_usd = venue_price_to_usd(lv, lbbo.bid_px, usdt_usd_rate);
        let long_ask_usd = venue_price_to_usd(lv, l_vwap_raw, usdt_usd_rate);
        let has_idle_pool = {
            let rm = self.risk.lock();
            [sv, lv].into_iter().any(|v| {
                rm.effective_free_margin_ratio(v)
                    .map(|r| r >= 0.75)
                    .unwrap_or(false)
            })
        };
        let mut q = score_carry_pair_with_exec_impact_and_pool(
            &self.cfg,
            symbol,
            asset_class,
            sv,
            lv,
            sf,
            lf,
            short_bid_usd,
            short_ask_usd,
            long_bid_usd,
            long_ask_usd,
            sbbo.spread_bps,
            lbbo.spread_bps,
            s_depth,
            l_depth,
            s_maker_fee,
            s_taker_fee,
            l_maker_fee,
            l_taker_fee,
            s_impact_bps,
            l_impact_bps,
            has_idle_pool,
        );
        // US equity carry entries are strictly gated to US Regular session (09:30-15:50 ET)
        if asset_class == AssetClass::UsEquity
            && UsEquitySession::at(Utc::now()) != UsEquitySession::Regular
        {
            q.eligible = false;
            q.reason = "equity_session_closed".to_string();
        }
        Some(q)
    }

    /// Score ALL valid venue pairs for a candidate: returns every `eligible == true` pair sorted by
    /// `score_apr_pct` descending so that when the top-1 pair hits a congested margin pool (e.g. HL/Backpack/Bulk),
    /// `step_once` seamlessly falls through to secondary eligible pairs on idle pools (PopDEX/Arcus/Lighter).
    /// If no pair is eligible, returns the single highest-scoring ineligible pair for dashboard transparency.
    fn all_pairs_for_candidate(
        &self,
        cand: &CarryCandidateConfig,
        funding: &HashMap<(VenueId, String), VenueFundingData>,
        usdt_usd_rate: f64,
    ) -> Vec<CarryCandidateQuote> {
        let mut eligible_pairs: Vec<CarryCandidateQuote> = Vec::new();
        let mut best_ineligible: Option<CarryCandidateQuote> = None;

        for i in 0..cand.venues.len() {
            for j in (i + 1)..cand.venues.len() {
                let v1 = cand.venues[i];
                let v2 = cand.venues[j];
                let (Some(f1), Some(f2)) = (
                    funding.get(&(v1, cand.symbol.clone())),
                    funding.get(&(v2, cand.symbol.clone())),
                ) else {
                    continue;
                };
                // Pick higher live APR as short_venue (collects funding when positive; pays less when negative)
                let (sv, lv) = if f1.live_apr_pct >= f2.live_apr_pct {
                    (v1, v2)
                } else {
                    (v2, v1)
                };
                let Some(q) = self.score_specific_pair(
                    &cand.symbol,
                    cand.asset_class,
                    sv,
                    lv,
                    funding,
                    usdt_usd_rate,
                ) else {
                    continue;
                };

                if q.eligible {
                    eligible_pairs.push(q);
                } else {
                    let better = match &best_ineligible {
                        None => true,
                        Some(prev) => q.score_apr_pct > prev.score_apr_pct,
                    };
                    if better {
                        best_ineligible = Some(q);
                    }
                }
            }
        }
        if !eligible_pairs.is_empty() {
            eligible_pairs.sort_by(|a, b| {
                b.score_apr_pct
                    .partial_cmp(&a.score_apr_pct)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            eligible_pairs
        } else {
            best_ineligible.into_iter().collect()
        }
    }

    async fn reconcile_and_process_exits(
        &self,
        funding: &HashMap<(VenueId, String), VenueFundingData>,
        quotes: &[CarryCandidateQuote],
        now: i64,
        usdt_usd_rate: f64,
    ) {
        let snapshot_guard = self.action.lock().await;
        if self.is_shutdown() { return; }
        // 0. Runtime on-chain orphan auto-adoption: if any tracked Carry symbol holds a matched
        //    delta-neutral short+long pair (>= $20/leg, <= 5% imbalance) across two freshly synced
        //    venues that is missing from `active_positions`, re-adopt it under active monitoring!
        if now - self.boot_ts_us >= 30_000_000 {
            let active_syms: HashSet<String> = self
                .state
                .lock()
                .active_positions
                .iter()
                .map(|p| p.symbol.to_uppercase())
                .collect();
            let maker_busy_sym: Option<String> = self
                .active_maker
                .lock()
                .as_ref()
                .map(|m| m.symbol.to_uppercase());
            let mut adopted: Vec<CarryPosition> = Vec::new();
            for sym in &self.candidate_symbols {
                if active_syms.contains(sym)
                    || maker_busy_sym.as_deref() == Some(sym.as_str())
                    || self.risk.lock().is_symbol_paused(sym)
                    || self.excluded_symbols.contains(sym)
                {
                    continue;
                }
                let raw_venue_pos: Vec<(VenueId, f64)> = {
                    let rm = self.risk.lock();
                    rm.accounts
                        .iter()
                        .filter(|(&v, acct)| {
                            acct.last_sync_us > self.boot_ts_us
                                && !self.is_venue_symbol_excluded(v, sym)
                        })
                        .map(|(&v, _)| (v, rm.position(v, sym)))
                        .filter(|&(_, q)| q.abs() > 1e-12)
                        .collect()
                };
                let venue_pos: Vec<(VenueId, f64)> = if raw_venue_pos.len() >= 2 {
                    let specs = self.specs.read();
                    raw_venue_pos
                        .into_iter()
                        .filter(|(v, _)| specs.contains_key(&(*v, sym.clone())))
                        .collect()
                } else {
                    Vec::new()
                };
                if venue_pos.len() < 2 {
                    continue;
                }
                let ref_px = {
                    let books = self.books.read();
                    venue_pos
                        .iter()
                        .find_map(|(v, _)| {
                            books
                                .get(&(*v, sym.clone()))
                                .and_then(|b| b.bbo())
                                .map(|b| b.mid)
                                .filter(|&p| p > 0.0)
                        })
                        .unwrap_or(0.0)
                };
                if let Some((sv, lv, qty)) = detect_orphaned_hedged_pair(&venue_pos, ref_px) {
                    let rt_fee = {
                        let specs = self.specs.read();
                        match (specs.get(&(sv, sym.clone())), specs.get(&(lv, sym.clone()))) {
                            (Some(ss), Some(ls)) => {
                                let mc = if self.cfg.maker_exec_enabled {
                                    choose_maker_leg(
                                        sv,
                                        lv,
                                        ss.maker_fee_bps,
                                        ss.taker_fee_bps,
                                        ls.maker_fee_bps,
                                        ls.taker_fee_bps,
                                        0.0,
                                        0.0,
                                    )
                                } else {
                                    None
                                };
                                match mc {
                                    Some(true) => 2.0 * (ss.maker_fee_bps + ls.taker_fee_bps),
                                    Some(false) => 2.0 * (ss.taker_fee_bps + ls.maker_fee_bps),
                                    None => 2.0 * (ss.taker_fee_bps + ls.taker_fee_bps),
                                }
                            }
                            _ => 8.6,
                        }
                    };
                    let (s_px, l_px) = {
                        let books = self.books.read();
                        let sp = books
                            .get(&(sv, sym.clone()))
                            .and_then(|b| b.bbo())
                            .map(|b| b.mid)
                            .unwrap_or(ref_px);
                        let lp = books
                            .get(&(lv, sym.clone()))
                            .and_then(|b| b.bbo())
                            .map(|b| b.mid)
                            .unwrap_or(ref_px);
                        (sp, lp)
                    };
                    let notional = qty * venue_price_to_usd(sv, s_px, usdt_usd_rate).max(ref_px);
                    warn!(
                        "[CARRY-ORPHAN-ADOPT] {} ({} S / {} L) qty={:.4} (~${:.1}/leg) found hedged on-chain outside state — re-adopting under active management!",
                        sym, sv, lv, qty, notional
                    );
                    self.telemetry.notify_telegram_key(
                        "arb.carry_orphan_adopt",
                        format!(
                            "🔄 [套利孤儿仓自动纳管] {} ({} 空 / {} 多) qty={:.4} (~${:.0}/腿) 已重新纳入监控与退出管理",
                            sym, sv, lv, qty, notional
                        ),
                    );
                    adopted.push(CarryPosition {
                        symbol: sym.clone(),
                        short_venue: sv,
                        long_venue: lv,
                        qty,
                        notional_usd: notional,
                        short_entry_px: s_px,
                        long_entry_px: l_px,
                        entry_basis_bps: 0.0,
                        roundtrip_fee_bps: rt_fee,
                        // Backdate by 24h so newly adopted legacy orphans can exit immediately if decayed/inverted
                        opened_ts_us: now - 24 * 3_600_000_000,
                        last_update_ts_us: now,
                        last_live_apr_pct: 0.0,
                        last_hist24_apr_pct: 0.0,
                        last_hist72_apr_pct: 0.0,
                        last_exit_basis_bps: 0.0,
                        est_cum_funding_usd: 0.0,
                        short_move_pct: 0.0,
                        min_liq_dist_pct: None,
                        min_venue_free_ratio: None,
                        stale_live_streak: 0,
                        severe_flip_streak: 0,
                        last_trade_ts_us: now - 24 * 3_600_000_000,
                        position_id: deterministic_legacy_position_id(
                            sym,
                            sv,
                            lv,
                            now - 24 * 3_600_000_000,
                        ),
                        version: 1,
                    });
                }
            }
            if !adopted.is_empty() {
                let mut st = self.state.lock();
                for p in adopted {
                    if !st.active_positions.iter().any(|x| x.symbol == p.symbol) {
                        st.active_positions.push(p);
                    }
                }
            }
        }

        let active_snapshot: Vec<CarryPosition> = self.state.lock().active_positions.clone();
        if active_snapshot.is_empty() {
            return;
        }
        let held_syms: HashSet<String> = active_snapshot.iter().map(|p| p.symbol.clone()).collect();
        let (crypto_cnt, equity_cnt) = self.entry_slot_counts(&active_snapshot);

        // Identify congested collateral pools (low free margin ratio, low absolute free collateral,
        // or Bulk gross notional near its liq headroom ceiling) so `smart_rotation` can BOTH:
        //   1) Avoid closing an idle-pool position for an un-deployable congested-pool candidate; and
        //   2) Rotate out a dead position sitting on a congested pool (e.g. HL/Backpack/Bulk) even when
        //      global slots aren't full, freeing margin directly for a high-APR candidate needing that pool!
        let congested_pools: HashSet<VenueId> = {
            let rm = self.risk.lock();
            let mut gross_by_pool: HashMap<VenueId, f64> = HashMap::new();
            for p in &active_snapshot {
                *gross_by_pool.entry(canonical_pool_venue(p.short_venue)).or_insert(0.0) += p.notional_usd;
                *gross_by_pool.entry(canonical_pool_venue(p.long_venue)).or_insert(0.0) += p.notional_usd;
            }
            let min_add = self.cfg.min_scaled_notional_usd.max(100.0);
            let req_ratio = (self.cfg.min_liq_distance_pct + ENTRY_LIQ_HEADROOM_BUFFER_PCT) / 100.0;
            let tight_ratio_thresh = (rm.cfg.min_free_margin_ratio + 0.06).min(0.42);
            let mut out = HashSet::new();
            for (pk, eq, free, ratio) in rm.pool_margin_snapshots() {
                let tight_margin = ratio < tight_ratio_thresh || free < min_add * 0.85;
                let tight_bulk = pk == VenueId::Bulk
                    && self.cfg.min_liq_distance_pct > 0.0
                    && gross_by_pool.get(&pk).copied().unwrap_or(0.0) + min_add
                        > eq / (req_ratio + 0.08);
                if tight_margin || tight_bulk {
                    out.insert(pk);
                }
            }
            out
        };

        let mut to_prune: Vec<String> = Vec::new();
        let mut to_exit: Vec<(CarryPosition, &'static str, f64, f64)> = Vec::new();
        let mut orig_exit_decisions: HashMap<String, String> = HashMap::new();
        // Track smart_rotation candidates separately so at most ONE weakest position rotates per asset class
        // AFTER `to_exit` executes (unfilled `to_exit` retries can NEVER paralyze `smart_rotation`!).
        let mut rot_candidates: Vec<(CarryPosition, f64, f64, f64, f64)> = Vec::new();

        for mut pos in active_snapshot {
            // 1. Safe on-chain flat prune: ONLY prune when BOTH legs have loaded specs, BOTH venues
            //    completed fresh REST reconciles AFTER boot & AFTER last trade, AND both legs are flat!
            {
                let (s_pos, l_pos, s_sync_us, l_sync_us) = {
                    let rm = self.risk.lock();
                    (
                        rm.position(pos.short_venue, &pos.symbol),
                        rm.position(pos.long_venue, &pos.symbol),
                        rm.accounts.get(&pos.short_venue).map(|a| a.last_sync_us).unwrap_or(0),
                        rm.accounts.get(&pos.long_venue).map(|a| a.last_sync_us).unwrap_or(0),
                    )
                };
                let (has_s_spec, has_l_spec, min_b) = {
                    let specs = self.specs.read();
                    let ss = specs.get(&(pos.short_venue, pos.symbol.clone()));
                    let ls = specs.get(&(pos.long_venue, pos.symbol.clone()));
                    let mb = ss
                        .map(|s| s.min_base)
                        .or_else(|| ls.map(|s| s.min_base))
                        .unwrap_or(1e-6);
                    (ss.is_some(), ls.is_some(), mb)
                };
                if should_prune_flat_carry_position(
                    now,
                    self.boot_ts_us,
                    pos.opened_ts_us,
                    pos.last_trade_ts_us,
                    has_s_spec,
                    has_l_spec,
                    s_sync_us,
                    l_sync_us,
                    s_pos,
                    l_pos,
                    min_b,
                ) {
                    info!(
                        "[CARRY] {} verified flat on-chain on both {} & {} — pruning from state",
                        pos.symbol, pos.short_venue, pos.long_venue
                    );
                    to_prune.push(pos.symbol.clone());
                    continue;
                }
            }

            // 2. Update live funding & accrued estimate
            let (has_live_funding, live_spr, h24_spr, h72_spr) = match (
                funding.get(&(pos.short_venue, pos.symbol.clone())),
                funding.get(&(pos.long_venue, pos.symbol.clone())),
            ) {
                (Some(sf), Some(lf)) => (
                    true,
                    sf.live_apr_pct - lf.live_apr_pct,
                    sf.avg24_apr_pct - lf.avg24_apr_pct,
                    sf.avg72_apr_pct - lf.avg72_apr_pct,
                ),
                _ => (
                    false,
                    pos.last_live_apr_pct,
                    pos.last_hist24_apr_pct,
                    pos.last_hist72_apr_pct,
                ),
            };
            pos.severe_flip_streak = if has_live_funding
                && self.cfg.severe_flip_exit_apr_pct < 0.0
                && live_spr <= self.cfg.severe_flip_exit_apr_pct
            {
                pos.severe_flip_streak.saturating_add(1)
            } else {
                0
            };
            if has_live_funding {
                let stale_live_apr = (self.cfg.exit_apr_pct * 0.5).min(3.0);
                if live_spr < stale_live_apr {
                    pos.stale_live_streak = pos.stale_live_streak.saturating_add(1);
                } else {
                    pos.stale_live_streak = 0;
                }
            }
            let dt_hours =
                ((now - pos.last_update_ts_us).max(0) as f64 / 3_600_000_000.0).min(1.0);
            let delta_fund_usd = pos.notional_usd * (live_spr / 100.0) * (dt_hours / HOURS_PER_YEAR);
            pos.est_cum_funding_usd += delta_fund_usd;
            if let Some(obs) = &self.basis_observer {
                if delta_fund_usd.is_finite() && delta_fund_usd.abs() > 1e-12 && dt_hours > 0.0 {
                    let window_id = now / 3_600_000_000;
                    let s_fx = if pos.short_venue == VenueId::PopDex {
                        usdt_usd_rate
                    } else {
                        1.0
                    };
                    let l_fx = if pos.long_venue == VenueId::PopDex {
                        usdt_usd_rate
                    } else {
                        1.0
                    };
                    let mut ledger = obs.ledger.lock();
                    if let (Some(sf), Some(lf)) = (
                        funding.get(&(pos.short_venue, pos.symbol.clone())),
                        funding.get(&(pos.long_venue, pos.symbol.clone())),
                    ) {
                        let s_usd = pos.notional_usd
                            * (sf.live_apr_pct / 100.0)
                            * (dt_hours / HOURS_PER_YEAR);
                        let l_usd = -pos.notional_usd
                            * (lf.live_apr_pct / 100.0)
                            * (dt_hours / HOURS_PER_YEAR);
                        if s_usd.is_finite() && s_usd.abs() > 1e-12 {
                            ledger.ingest_funding(LedgerFundingInput {
                                position_id: pos.position_id.clone(),
                                symbol: pos.symbol.clone(),
                                account_alias: pos.short_venue.account_alias().to_string(),
                                venue: pos.short_venue,
                                window_id,
                                settlement_id: format!(
                                    "est-accrual-{}-{}-{}",
                                    pos.position_id,
                                    pos.short_venue.as_str(),
                                    now
                                ),
                                ts_us: now,
                                amount_quote: s_usd / s_fx.max(1e-9),
                                fx_to_usd: s_fx,
                                fx_reliable: true,
                                is_settled: false,
                            });
                        }
                        if l_usd.is_finite() && l_usd.abs() > 1e-12 {
                            ledger.ingest_funding(LedgerFundingInput {
                                position_id: pos.position_id.clone(),
                                symbol: pos.symbol.clone(),
                                account_alias: pos.long_venue.account_alias().to_string(),
                                venue: pos.long_venue,
                                window_id,
                                settlement_id: format!(
                                    "est-accrual-{}-{}-{}",
                                    pos.position_id,
                                    pos.long_venue.as_str(),
                                    now
                                ),
                                ts_us: now,
                                amount_quote: l_usd / l_fx.max(1e-9),
                                fx_to_usd: l_fx,
                                fx_reliable: true,
                                is_settled: false,
                            });
                        }
                    } else {
                        ledger.ingest_funding(LedgerFundingInput {
                            position_id: pos.position_id.clone(),
                            symbol: pos.symbol.clone(),
                            account_alias: pos.short_venue.account_alias().to_string(),
                            venue: pos.short_venue,
                            window_id,
                            settlement_id: format!("est-accrual-net-{}-{}", pos.position_id, now),
                            ts_us: now,
                            amount_quote: delta_fund_usd / s_fx.max(1e-9),
                            fx_to_usd: s_fx,
                            fx_reliable: true,
                            is_settled: false,
                        });
                    }
                }
            }
            pos.last_live_apr_pct = live_spr;
            pos.last_hist24_apr_pct = h24_spr;
            pos.last_hist72_apr_pct = h72_spr;
            pos.last_update_ts_us = now;

            // Refresh live roundtrip fee from current exchange specs (accounts for Maker+Taker when enabled)
            {
                let specs = self.specs.read();
                if let (Some(ss), Some(ls)) = (
                    specs.get(&(pos.short_venue, pos.symbol.clone())),
                    specs.get(&(pos.long_venue, pos.symbol.clone())),
                ) {
                    let eff_rt = if self.cfg.maker_exec_enabled {
                        match choose_maker_leg(
                            pos.short_venue,
                            pos.long_venue,
                            ss.maker_fee_bps,
                            ss.taker_fee_bps,
                            ls.maker_fee_bps,
                            ls.taker_fee_bps,
                            0.0,
                            0.0,
                        ) {
                            Some(true) => 2.0 * (ss.maker_fee_bps + ls.taker_fee_bps),
                            Some(false) => 2.0 * (ss.taker_fee_bps + ls.maker_fee_bps),
                            None => 2.0 * (ss.taker_fee_bps + ls.taker_fee_bps),
                        }
                    } else {
                        2.0 * (ss.taker_fee_bps + ls.taker_fee_bps)
                    };
                    pos.roundtrip_fee_bps = eff_rt;
                }
            }

            // Keep entry_basis_bps in USD-normalized terms so PopDEX USDT/USDC FX cancels cleanly with exit_basis_bps:
            // real USD price PnL == (S0 - S1)*fx + (L1 - L0) <=> (S0*fx/L0 - 1) + (L1/(S1*fx) - 1).
            if pos.short_entry_px > 0.0
                && pos.long_entry_px > 0.0
                && (pos.short_venue == VenueId::PopDex || pos.long_venue == VenueId::PopDex)
            {
                let s_ent_usd = venue_price_to_usd(pos.short_venue, pos.short_entry_px, usdt_usd_rate);
                let l_ent_usd = venue_price_to_usd(pos.long_venue, pos.long_entry_px, usdt_usd_rate);
                if l_ent_usd > 0.0 {
                    pos.entry_basis_bps = (s_ent_usd / l_ent_usd - 1.0) * 1e4;
                }
            }

            // Current exit basis: when passive Maker close is enabled, evaluate realistic
            // Maker-assisted exit basis (passive Maker leg capped at <=12.5bp vs mid + L2-VWAP Taker hedge)
            // so wide-spread books don't lock 0% APR zombies behind a phantom dual-Taker crossing cost!
            let (ss_cloned, ls_cloned) = {
                let specs = self.specs.read();
                (
                    specs.get(&(pos.short_venue, pos.symbol.clone())).cloned(),
                    specs.get(&(pos.long_venue, pos.symbol.clone())).cloned(),
                )
            };
            let exit_basis_bps = {
                let books = self.books.read();
                let sb_opt = books.get(&(pos.short_venue, pos.symbol.clone()));
                let lb_opt = books.get(&(pos.long_venue, pos.symbol.clone()));
                let ss_opt = ss_cloned.as_ref();
                let ls_opt = ls_cloned.as_ref();
                match (sb_opt, lb_opt) {
                    (Some(sb), Some(lb)) => {
                        let maker_choice = match (self.cfg.maker_exec_enabled, ss_opt, ls_opt, sb.bbo(), lb.bbo()) {
                            (true, Some(ss), Some(ls), Some(bs), Some(bl)) => {
                                let est_ntl = pos.notional_usd.max(50.0);
                                let si = sb
                                    .estimate_taker_vwap(Side::Buy, est_ntl)
                                    .map(|(_, imp)| imp)
                                    .unwrap_or(25.0);
                                let li = lb
                                    .estimate_taker_vwap(Side::Sell, est_ntl)
                                    .map(|(_, imp)| imp)
                                    .unwrap_or(25.0);
                                choose_maker_leg_with_impact(
                                    pos.short_venue,
                                    pos.long_venue,
                                    ss.maker_fee_bps,
                                    ss.taker_fee_bps,
                                    ls.maker_fee_bps,
                                    ls.taker_fee_bps,
                                    bs.spread_bps,
                                    bl.spread_bps,
                                    si,
                                    li,
                                )
                                .filter(|&is_short| {
                                    let mv = if is_short { pos.short_venue } else { pos.long_venue };
                                    self.adapters.get(&mv).map(|a| a.supports_maker()).unwrap_or(false)
                                })
                            }
                            _ => None,
                        };
                        calc_maker_assisted_exit_basis_bps(
                            pos.short_venue,
                            pos.long_venue,
                            sb,
                            lb,
                            ss_opt,
                            ls_opt,
                            pos.notional_usd.max(50.0),
                            maker_choice,
                            usdt_usd_rate,
                        )
                        .unwrap_or(-pos.entry_basis_bps)
                    }
                    _ => -pos.entry_basis_bps,
                }
            };
            pos.last_exit_basis_bps = exit_basis_bps;

            // Save updated accrual & live metrics back to state
            {
                let mut st = self.state.lock();
                if let Some(p) = st.active_positions.iter_mut().find(|x| x.symbol == pos.symbol) {
                    *p = pos.clone();
                }
            }

            let is_eq = self.is_equity_symbol(&pos.symbol);
            let pos_s_pool = canonical_pool_venue(pos.short_venue);
            let pos_l_pool = canonical_pool_venue(pos.long_venue);
            let pos_on_congested =
                congested_pools.contains(&pos_s_pool) || congested_pools.contains(&pos_l_pool);
            let slot_full = if self.cfg.max_equity_positions > 0 {
                if is_eq {
                    equity_cnt >= self.cfg.max_equity_positions
                } else {
                    crypto_cnt >= self.cfg.max_active_positions
                }
            } else {
                crypto_cnt + equity_cnt >= self.cfg.max_active_positions
            };
            let matches_class = |q: &&CarryCandidateQuote| -> bool {
                if self.cfg.max_equity_positions == 0 {
                    true
                } else if is_eq {
                    q.asset_class == AssetClass::UsEquity
                } else {
                    q.asset_class == AssetClass::Crypto
                }
            };
            // Only consider a replacement candidate deployable after closing `pos` if every congested
            // pool it requires is freed by `pos` itself (never close an idle-pool leg to chase a blocked pool!).
            let deployable_after_pos = |q: &&CarryCandidateQuote| -> bool {
                [q.short_venue, q.long_venue].into_iter().all(|v| {
                    let pk = canonical_pool_venue(v);
                    !congested_pools.contains(&pk) || pk == pos_s_pool || pk == pos_l_pool
                })
            };
            let needs_pos_congested_pool = |q: &&CarryCandidateQuote| -> bool {
                [q.short_venue, q.long_venue].into_iter().any(|v| {
                    let pk = canonical_pool_venue(v);
                    congested_pools.contains(&pk) && (pk == pos_s_pool || pk == pos_l_pool)
                })
            };
            let (pos_best_alt, pos_pool_full) = if slot_full {
                let alt = quotes.iter().find(|q| {
                    q.eligible
                        && !held_syms.contains(&q.symbol)
                        && matches_class(q)
                        && deployable_after_pos(q)
                });
                (alt, true)
            } else if pos_on_congested {
                // Global slots have room, but this position ties up a congested pool needed by a strong alt:
                let alt = quotes.iter().find(|q| {
                    q.eligible
                        && !held_syms.contains(&q.symbol)
                        && matches_class(q)
                        && deployable_after_pos(q)
                        && needs_pos_congested_pool(q)
                });
                (alt, alt.is_some())
            } else {
                (None, false)
            };

            if let ExitDecision::Exit(reason) = evaluate_carry_exit(
                &self.cfg,
                &pos,
                now,
                live_spr,
                h24_spr,
                exit_basis_bps,
                pos_best_alt,
                pos_pool_full,
            ) {
                orig_exit_decisions.insert(pos.symbol.clone(), format!("exit:{reason}"));
                // Routine (non-emergency) exits on US equities wait for US Regular session (09:30-15:50 ET)
                // so we never cross thin/wide overnight spreads. (15s anti-liquidation valve still fires 24/7.)
                if self.equity_symbols.contains(&pos.symbol.to_uppercase())
                    && UsEquitySession::at(Utc::now()) != UsEquitySession::Regular
                {
                    debug!(
                        "[CARRY] deferring routine exit ({}) on US equity {} until regular session",
                        reason, pos.symbol
                    );
                    continue;
                }
                if reason == "smart_rotation" {
                    let stale_live_apr = (self.cfg.exit_apr_pct * 0.5).min(3.0);
                    let cur_eff = if live_spr < stale_live_apr && pos.stale_live_streak >= 12 {
                        0.75 * live_spr + 0.25 * h24_spr
                    } else {
                        live_spr.max(h24_spr)
                    };
                    rot_candidates.push((pos, live_spr, h24_spr, exit_basis_bps, cur_eff));
                } else {
                    to_exit.push((pos, reason, live_spr, h24_spr));
                }
            } else {
                orig_exit_decisions.insert(pos.symbol.clone(), "hold".to_string());
            }
        }

        let mut freed_crypto: usize = 0;
        let mut freed_equity: usize = 0;
        if !to_prune.is_empty() {
            for sym in &to_prune {
                if self.is_equity_symbol(sym) {
                    freed_equity += 1;
                } else {
                    freed_crypto += 1;
                }
            }
            let mut st = self.state.lock();
            st.active_positions
                .retain(|p| !to_prune.contains(&p.symbol));
        }

        drop(snapshot_guard);
        if self.basis_observer.is_some() {
            let _ = self.observe_basis_tick(Some(&orig_exit_decisions));
        }
        for (pos, reason, live_spr, h24_spr) in to_exit {
            let _action = self.action.lock().await;
            if self.is_shutdown() { return; }
            // A queued safety action may have healed or closed this position.
            if !self.state.lock().active_positions.iter().any(|p| {
                p.symbol == pos.symbol && p.opened_ts_us == pos.opened_ts_us
                    && p.last_trade_ts_us == pos.last_trade_ts_us && p.qty == pos.qty
            }) {
                continue;
            }
            if self.shadow_mode {
                info!(
                    "[CARRY-SHADOW-EXIT] {} reason={} live={:+.1}% h24={:+.1}%",
                    pos.symbol, reason, live_spr, h24_spr
                );
                continue;
            }
            info!(
                "[CARRY-EXIT-TRIG] {} ({} S / {} L) reason={} live={:+.1}% h24={:+.1}% accrued=${:+.3}",
                pos.symbol, pos.short_venue, pos.long_venue, reason, live_spr, h24_spr, pos.est_cum_funding_usd
            );
            if self.close_carry_position(&pos, reason).await {
                if self.is_equity_symbol(&pos.symbol) {
                    freed_equity += 1;
                } else {
                    freed_crypto += 1;
                }
            }
        }

        // Execute smart_rotation AFTER `to_exit` so an unfilled zombie retry (e.g. ZRO/KIOXIA) NEVER
        // blocks rotating out another decayed position! At most ONE rotation per asset class if no slot
        // actually freed up in that class during this cycle.
        if !rot_candidates.is_empty() && !self.is_shutdown() {
            rot_candidates.sort_by(|a, b| {
                a.4.partial_cmp(&b.4)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| {
                        b.3.partial_cmp(&a.3)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
            });
            let mut rot_cr_done = freed_crypto > 0;
            let mut rot_eq_done = freed_equity > 0;
            for (pos, live_spr, h24_spr, _, _) in rot_candidates {
                let is_eq = self.is_equity_symbol(&pos.symbol);
                if (is_eq && rot_eq_done) || (!is_eq && rot_cr_done) {
                    continue;
                }
                let _action = self.action.lock().await;
                if self.is_shutdown() { return; }
                if !self.state.lock().active_positions.iter().any(|p| {
                    p.symbol == pos.symbol && p.opened_ts_us == pos.opened_ts_us
                        && p.last_trade_ts_us == pos.last_trade_ts_us && p.qty == pos.qty
                }) {
                    continue;
                }
                if self.shadow_mode {
                    info!(
                        "[CARRY-SHADOW-EXIT] {} reason=smart_rotation live={:+.1}% h24={:+.1}%",
                        pos.symbol, live_spr, h24_spr
                    );
                    if is_eq { rot_eq_done = true; } else { rot_cr_done = true; }
                    continue;
                }
                info!(
                    "[CARRY-EXIT-TRIG] {} ({} S / {} L) reason=smart_rotation live={:+.1}% h24={:+.1}% accrued=${:+.3}",
                    pos.symbol, pos.short_venue, pos.long_venue, live_spr, h24_spr, pos.est_cum_funding_usd
                );
                if self.close_carry_position(&pos, "smart_rotation").await {
                    if is_eq { rot_eq_done = true; } else { rot_cr_done = true; }
                }
            }
        }
    }

    /// Low-frequency passive ALO Maker execution on a non-Lighter leg (`Arcus`, `PopDex`, `HlMain`, `EntropyIo`).
    /// Never runs on Lighter so shared Lighter Nonce/RPM with `perp-vol-rs` is completely untouched.
    /// Returns `Some(MakerFillResult)` if any fill occurred; `None` if cancelled flat.
    /// On hedgeable partial fills, returns in **0ms** and spawns a background cancel+drain task so
    /// Leg 2 Taker hedging fires immediately before toxic flow sweeps the partner book, while any
    /// cancel-race extra fills are caught up cleanly via `late_fill_handle`.
    #[allow(clippy::too_many_arguments)]
    async fn execute_maker_leg(
        &self,
        symbol: &str,
        v1: VenueId,
        side1: Side,
        adp1: &Arc<dyn ExchangeAdapter>,
        spec1: &InstrumentSpec,
        v2: VenueId,
        side2: Side,
        qty: f64,
        reduce_only: bool,
        min_hedge_notional_usd: f64,
        basis_guard: MakerBasisGuard,
        usdt_fx: f64,
    ) -> Option<MakerFillResult> {
        let wait_secs = self.cfg.maker_wait_secs.clamp(5, 90);
        let requote_secs = self.cfg.maker_requote_interval_secs.clamp(3, 30);
        let toxic_pull_bps = self.cfg.maker_leader_toxic_pull_bps;
        let chase_bps = self.cfg.maker_leader_chase_bps;
        let toxic_settle_ms = self.cfg.maker_toxic_settle_ms.clamp(200, 3_000);
        let deadline = Instant::now() + Duration::from_secs(wait_secs);

        let mut total_filled = 0.0f64;
        let mut px_notional = 0.0f64;
        let mut last_fill_ts = now_us();
        let mut seen_tids: HashSet<String> = HashSet::new();
        let mut leader_requotes_used: u32 = 0;

        let drain_fills = |rx: &mut mpsc::UnboundedReceiver<FillEvent>,
                           tot: &mut f64,
                           pntl: &mut f64,
                           lts: &mut i64,
                           seen: &mut HashSet<String>| {
            while let Ok(f) = rx.try_recv() {
                if !f.trade_id.is_empty() && !seen.insert(f.trade_id.clone()) {
                    continue;
                }
                if f.qty_delta > 1e-12 && f.price > 0.0 {
                    *tot += f.qty_delta;
                    *pntl += f.qty_delta * f.price;
                    *lts = f.recv_ts_us.max(*lts);
                }
            }
        };

        let calc_live_basis_bps = |quote_px: f64, b2_book: &OrderBook| -> Option<f64> {
            let bbo2 = b2_book.bbo()?;
            let est_ntl = qty * quote_px;
            // Use real L2 VWAP on the Taker hedge leg so thin hedge books are caught BEFORE resting Maker gets sniped!
            let hedge_px = b2_book
                .estimate_taker_vwap(side2, est_ntl)
                .map(|(vwap, _)| vwap)
                .unwrap_or_else(|| match side2 {
                    Side::Buy => bbo2.ask_px,
                    Side::Sell => bbo2.bid_px,
                });
            let (s_usd, l_usd) = match (side1, side2) {
                (Side::Sell, Side::Buy) => (
                    venue_price_to_usd(v1, quote_px, usdt_fx),
                    venue_price_to_usd(v2, hedge_px, usdt_fx),
                ),
                (Side::Buy, Side::Sell) => (
                    venue_price_to_usd(v2, hedge_px, usdt_fx),
                    venue_price_to_usd(v1, quote_px, usdt_fx),
                ),
                _ => return Some(0.0),
            };
            if l_usd <= 0.0 {
                return None;
            }
            Some((s_usd / l_usd - 1.0) * 1e4)
        };

        let check_basis_ok =
            |quote_px: f64, b2_book: &OrderBook, extra_buf_bps: f64, anchor_basis: Option<f64>| -> bool {
                if matches!(basis_guard, MakerBasisGuard::Unrestricted) {
                    return true;
                }
                let Some(basis_bps) = calc_live_basis_bps(quote_px, b2_book) else {
                    return false;
                };
                maker_basis_guard_ok(basis_guard, &self.cfg, basis_bps, extra_buf_bps, anchor_basis)
            };

        let max_attempts = (wait_secs / requote_secs).max(1) + 2 + CARRY_MAKER_MAX_LEADER_REQUOTES as u64;
        for attempt_idx in 0..max_attempts {
            // Emergency exits never enter `execute_maker_leg`; any resting Maker wait yields promptly
            // when emergency protection signals preemption (cancels/drains/hedges any fill cleanly).
            let emergency_preempted = self.emergency_preempt.load(Ordering::SeqCst);
            if Instant::now() >= deadline || self.is_shutdown() || emergency_preempted {
                if emergency_preempted {
                    info!(
                        "[CARRY-MAKER-PREEMPT] {} {} {} stopping routine Maker loop for emergency protection",
                        symbol, v1, side1
                    );
                }
                break;
            }
            if !reduce_only && self.basis_observer.is_some() {
                let dp = if attempt_idx == 0 {
                    EntryDecisionPoint::PreMakerPlace
                } else {
                    EntryDecisionPoint::PreMakerRequote
                };
                self.observe_maker_open_point(dp, symbol, v1, side1, v2, qty, usdt_fx);
            }
            let (quote_px, initial_basis_opt, bn_anchor_mid) = {
                let books = self.books.read();
                let Some(b1_book) = books
                    .get(&(v1, symbol.to_string()))
                    .filter(|b| b.is_fresh(self.book_stale_ms))
                else {
                    break;
                };
                let Some(b2_book) = books
                    .get(&(v2, symbol.to_string()))
                    .filter(|b| b.is_fresh(self.book_stale_ms))
                else {
                    break;
                };
                let Some(bbo1) = b1_book.bbo() else {
                    break;
                };
                let Some(qpx) = calc_basis_targeted_maker_px(
                    v1,
                    side1,
                    &bbo1,
                    spec1,
                    v2,
                    side2,
                    b2_book,
                    qty,
                    basis_guard,
                    usdt_fx,
                ) else {
                    debug!(
                        "[CARRY-MAKER] {} {} {} skipped pre-place (target basis >6bp behind BBO)",
                        symbol, v1, side1
                    );
                    break;
                };
                if qpx <= 0.0 || !check_basis_ok(qpx, b2_book, 0.3, None) {
                    debug!(
                        "[CARRY-MAKER] {} {} {} aborted pre-place (px={:.6} adverse L2 VWAP basis)",
                        symbol, v1, side1, qpx
                    );
                    break;
                }
                let bn_mid = books
                    .get(&(VenueId::BinanceF, symbol.to_string()))
                    .filter(|b| b.is_fresh(5_000))
                    .and_then(|b| b.bbo())
                    .map(|bb| bb.mid)
                    .filter(|&m| m > 0.0);
                (qpx, calc_live_basis_bps(qpx, b2_book), bn_mid)
            };

            let cloid = self.next_cloid(v1);
            let attempt_start_us = now_us();
            let pos_before_attempt = self.risk.lock().position(v1, symbol);
            let (fill_tx, mut fill_rx) = mpsc::unbounded_channel::<FillEvent>();
            let (status_tx, mut status_rx) = watch::channel::<Option<OrderStatus>>(None);

            // Register BEFORE placing so a synchronous WS fill arriving ahead of REST ACK is never missed!
            *self.active_maker.lock() = Some(ActiveCarryMaker {
                venue: v1,
                symbol: symbol.to_string(),
                side: side1,
                cloid: cloid.clone(),
                order_id: None,
                fill_tx,
                status_tx,
            });

            let out = adp1
                .place_maker_alo(MakerOrderReq {
                    symbol: symbol.to_string(),
                    side: side1,
                    price: quote_px,
                    qty,
                    reduce_only,
                    client_order_id: cloid.clone(),
                })
                .await;

            drain_fills(
                &mut fill_rx,
                &mut total_filled,
                &mut px_notional,
                &mut last_fill_ts,
                &mut seen_tids,
            );
            if total_filled <= 1e-12 && out.filled_qty > 1e-12 {
                total_filled = out.filled_qty;
                px_notional = out.filled_qty * out.avg_px.unwrap_or(quote_px);
                last_fill_ts = now_us();
            }

            let oid_opt = out.order_id.clone().filter(|s| !s.is_empty());
            if out.status == OrderStatus::Rejected || oid_opt.is_none() {
                if total_filled > 1e-12 {
                    self.active_maker.lock().take();
                    return Some(MakerFillResult {
                        filled_qty: total_filled,
                        avg_px: px_notional / total_filled,
                        last_fill_ts,
                        late_fill_handle: None,
                    });
                }
                self.active_maker.lock().take();
                debug!(
                    "[CARRY-MAKER] {} {} {} ALO rejected/no-oid (rl={} err={:?})",
                    symbol, v1, side1, out.rate_limited, out.err
                );
                if out.rate_limited || Instant::now() + Duration::from_secs(2) >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1500)).await;
                continue;
            }

            let oid = oid_opt.unwrap();
            {
                let mut g = self.active_maker.lock();
                if let Some(slot) = g.as_mut() {
                    if slot.cloid == cloid {
                        slot.order_id = Some(oid.clone());
                    }
                }
            }

            let order_usd = venue_price_to_usd(v1, qty * quote_px, usdt_fx);
            let open_dust_floor_usd =
                calc_open_dust_floor_usd(reduce_only, order_usd, min_hedge_notional_usd);
            let mut first_fill_at: Option<Instant> = None;

            // If already filled during placement ACK, return in 0ms (cancelling any remainder asynchronously)
            // UNLESS the partial fill is still below min_hedge_notional_usd (or brief 2s open dust grace).
            if total_filled > 1e-12 {
                let f_at = *first_fill_at.get_or_insert_with(Instant::now);
                let filled_usd = venue_price_to_usd(v1, px_notional, usdt_fx);
                let tiny_partial = should_keep_resting_partial_with_open_grace(
                    total_filled,
                    qty,
                    filled_usd,
                    min_hedge_notional_usd,
                    open_dust_floor_usd,
                    f_at.elapsed().as_millis() as u64,
                ) && Instant::now() < deadline;
                if !tiny_partial {
                    let late_fill_handle = if total_filled < qty * 0.995 {
                        Some(spawn_parallel_maker_cancel(
                            Arc::clone(&self.active_maker),
                            Arc::clone(adp1),
                            symbol.to_string(),
                            oid,
                            cloid,
                            fill_rx,
                            seen_tids,
                        ))
                    } else {
                        self.active_maker.lock().take();
                        None
                    };
                    return Some(MakerFillResult {
                        filled_qty: total_filled,
                        avg_px: px_notional / total_filled,
                        last_fill_ts,
                        late_fill_handle,
                    });
                }
            }

            let placed_at = Instant::now();
            // 50ms fast watch loop (5x faster than 250ms) so toxic hedge-leg jumps trigger immediate cancel
            let mut tick = tokio::time::interval(Duration::from_millis(50));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            tick.tick().await;

            let mut need_requote = false;
            loop {
                tokio::select! {
                    biased;
                    Some(f) = fill_rx.recv() => {
                        if f.trade_id.is_empty() || seen_tids.insert(f.trade_id.clone()) {
                            if f.qty_delta > 1e-12 && f.price > 0.0 {
                                total_filled += f.qty_delta;
                                px_notional += f.qty_delta * f.price;
                                last_fill_ts = f.recv_ts_us.max(last_fill_ts);
                            }
                        }
                        // Drain all fills already queued from the same WS burst with ZERO sleep!
                        drain_fills(&mut fill_rx, &mut total_filled, &mut px_notional, &mut last_fill_ts, &mut seen_tids);
                        if total_filled > 1e-12 {
                            let f_at = *first_fill_at.get_or_insert_with(Instant::now);
                            let filled_usd = venue_price_to_usd(v1, px_notional, usdt_fx);
                            if should_keep_resting_partial_with_open_grace(
                                total_filled,
                                qty,
                                filled_usd,
                                min_hedge_notional_usd,
                                open_dust_floor_usd,
                                f_at.elapsed().as_millis() as u64,
                            ) && Instant::now() < deadline
                            {
                                debug!(
                                    "[CARRY-MAKER] {} {} {} small partial fill ${:.2} (min=${:.2}/dust=${:.2}, {}ms) — keeping resting order alive briefly",
                                    symbol, v1, side1, filled_usd, min_hedge_notional_usd, open_dust_floor_usd, f_at.elapsed().as_millis()
                                );
                                continue;
                            }
                            let late_fill_handle = if total_filled < qty * 0.995 {
                                Some(spawn_parallel_maker_cancel(
                                    Arc::clone(&self.active_maker),
                                    Arc::clone(adp1),
                                    symbol.to_string(),
                                    oid,
                                    cloid,
                                    fill_rx,
                                    seen_tids,
                                ))
                            } else {
                                self.active_maker.lock().take();
                                None
                            };
                            return Some(MakerFillResult {
                                filled_qty: total_filled,
                                avg_px: px_notional / total_filled,
                                last_fill_ts,
                                late_fill_handle,
                            });
                        }
                    }
                    Ok(()) = status_rx.changed() => {
                        let st = *status_rx.borrow();
                        if matches!(st, Some(OrderStatus::Canceled | OrderStatus::Rejected | OrderStatus::Filled)) {
                            drain_fills(&mut fill_rx, &mut total_filled, &mut px_notional, &mut last_fill_ts, &mut seen_tids);
                            if total_filled <= 1e-12 || (st == Some(OrderStatus::Filled) && total_filled < qty * 0.995) {
                                let wait_end = Instant::now() + Duration::from_millis(400);
                                while total_filled <= 1e-12 || (st == Some(OrderStatus::Filled) && total_filled < qty * 0.995) {
                                    let rem = wait_end.saturating_duration_since(Instant::now());
                                    if rem.is_zero() {
                                        break;
                                    }
                                    match tokio::time::timeout(rem, fill_rx.recv()).await {
                                        Ok(Some(f)) => {
                                            if f.trade_id.is_empty() || seen_tids.insert(f.trade_id.clone()) {
                                                if f.qty_delta > 1e-12 && f.price > 0.0 {
                                                    total_filled += f.qty_delta;
                                                    px_notional += f.qty_delta * f.price;
                                                    last_fill_ts = f.recv_ts_us.max(last_fill_ts);
                                                }
                                            }
                                            tokio::time::sleep(Duration::from_millis(30)).await;
                                            drain_fills(&mut fill_rx, &mut total_filled, &mut px_notional, &mut last_fill_ts, &mut seen_tids);
                                            if st != Some(OrderStatus::Filled) || total_filled >= qty * 0.995 {
                                                break;
                                            }
                                        }
                                        _ => break,
                                    }
                                }
                                drain_fills(&mut fill_rx, &mut total_filled, &mut px_notional, &mut last_fill_ts, &mut seen_tids);
                            }
                            self.active_maker.lock().take();
                            if total_filled <= 1e-12 {
                                let (pos_now, v1_lf) = {
                                    let rm = self.risk.lock();
                                    (rm.position(v1, symbol), rm.last_fill_ts(v1, symbol))
                                };
                                if let Some(rec_qty) = detect_missed_maker_fill_from_risk_delta(
                                    pos_before_attempt,
                                    pos_now,
                                    v1_lf,
                                    attempt_start_us,
                                    side1,
                                    qty,
                                    spec1.min_base,
                                ) {
                                    warn!(
                                        "[CARRY-MAKER-POS-DELTA-RECOVER] {} {} {} recovered fill via risk delta after {:?} ({:.6} -> {:.6}, qty={:.6}) — hedging immediately!",
                                        symbol, v1, side1, st, pos_before_attempt, pos_now, rec_qty
                                    );
                                    return Some(MakerFillResult {
                                        filled_qty: rec_qty,
                                        avg_px: quote_px,
                                        last_fill_ts: v1_lf.max(now_us()),
                                        late_fill_handle: None,
                                    });
                                }
                            }
                            if total_filled > 1e-12 {
                                return Some(MakerFillResult {
                                    filled_qty: total_filled,
                                    avg_px: px_notional / total_filled,
                                    last_fill_ts,
                                    late_fill_handle: None,
                                });
                            }
                            need_requote = st != Some(OrderStatus::Filled);
                            break;
                        }
                    }
                    _ = tick.tick() => {
                        // If a brand-new open was briefly waiting in its 2s dust grace and the grace has elapsed,
                        // return immediately (0ms) to hedge with parallel async cancel of any unfilled remainder.
                        if total_filled > 1e-12 {
                            let filled_usd = venue_price_to_usd(v1, px_notional, usdt_fx);
                            let since_ms = first_fill_at.map(|t| t.elapsed().as_millis() as u64).unwrap_or(0);
                            if !should_keep_resting_partial_with_open_grace(
                                total_filled,
                                qty,
                                filled_usd,
                                min_hedge_notional_usd,
                                open_dust_floor_usd,
                                since_ms,
                            ) {
                                let late_fill_handle = if total_filled < qty * 0.995 {
                                    Some(spawn_parallel_maker_cancel(
                                        Arc::clone(&self.active_maker),
                                        Arc::clone(adp1),
                                        symbol.to_string(),
                                        oid,
                                        cloid,
                                        fill_rx,
                                        seen_tids,
                                    ))
                                } else {
                                    self.active_maker.lock().take();
                                    None
                                };
                                return Some(MakerFillResult {
                                    filled_qty: total_filled,
                                    avg_px: px_notional / total_filled,
                                    last_fill_ts,
                                    late_fill_handle,
                                });
                            }
                        }
                        let emergency_preempted = self.emergency_preempt.load(Ordering::SeqCst);
                        let stop_now =
                            self.is_shutdown() || emergency_preempted || Instant::now() >= deadline;
                        if emergency_preempted {
                            info!(
                                "[CARRY-MAKER-PREEMPT] {} {} {} canceling resting routine ALO for emergency protection",
                                symbol, v1, side1
                            );
                        }
                        let mut adverse_abort = false;
                        let mut drift_requote = false;
                        let mut leader_action = LeaderMakerAction::Hold;
                        let mut leader_adv_bps = 0.0f64;
                        let mut leader_live_mid = 0.0f64;
                        if !stop_now {
                            let books = self.books.read();
                            // 1. Real-time Binance Futures Leader Toxic-Pull / Fast-Chase check (50ms cadence,
                            //    single books.read() lock -> 0ms reaction before slow DEX books get sniped!)
                            if let Some(anchor_mid) = bn_anchor_mid {
                                if let Some(live_mid) = books
                                    .get(&(VenueId::BinanceF, symbol.to_string()))
                                    .filter(|b| b.is_fresh(5_000))
                                    .and_then(|b| b.bbo())
                                    .map(|bb| bb.mid)
                                    .filter(|&m| m > 0.0)
                                {
                                    let rem = CARRY_MAKER_MAX_LEADER_REQUOTES
                                        .saturating_sub(leader_requotes_used);
                                    let (act, adv) = eval_carry_maker_leader_action(
                                        side1,
                                        anchor_mid,
                                        live_mid,
                                        placed_at.elapsed().as_millis() as u64,
                                        toxic_pull_bps,
                                        chase_bps,
                                        rem,
                                    );
                                    leader_action = act;
                                    leader_adv_bps = adv;
                                    leader_live_mid = live_mid;
                                }
                            }
                            if leader_action == LeaderMakerAction::Hold {
                                let b1 = books.get(&(v1, symbol.to_string())).and_then(|b| b.bbo());
                                let live_buf = match basis_guard {
                                    MakerBasisGuard::Open { .. } => 0.8,
                                    _ => 1.2,
                                };
                                if let Some(b2_book) = books.get(&(v2, symbol.to_string())) {
                                    if !check_basis_ok(quote_px, b2_book, live_buf, initial_basis_opt) {
                                        adverse_abort = true;
                                    }
                                }
                                if !adverse_abort && placed_at.elapsed().as_secs() >= requote_secs {
                                    if let (Some(ref bb1), Some(b2_book)) =
                                        (b1, books.get(&(v2, symbol.to_string())))
                                    {
                                        if let Some(fresh_px) = calc_basis_targeted_maker_px(
                                            v1,
                                            side1,
                                            bb1,
                                            spec1,
                                            v2,
                                            side2,
                                            b2_book,
                                            qty,
                                            basis_guard,
                                            usdt_fx,
                                        ) {
                                            if fresh_px > 0.0
                                                && ((fresh_px / quote_px) - 1.0).abs() * 1e4 >= 2.0
                                            {
                                                drift_requote = true;
                                            }
                                        } else {
                                            adverse_abort = true;
                                        }
                                    }
                                }
                            }
                        }

                        if stop_now || adverse_abort || drift_requote || leader_action != LeaderMakerAction::Hold {
                            let cancel_res = adp1.cancel_order(symbol, &oid, &cloid).await;
                            // Wait for cancel-race WS fills (HL/Arcus userFills can trail cancel ACK by 250-500ms).
                            // Using timeout on `fill_rx.recv()` returns immediately once a fill lands (with 30ms burst coalesce).
                            let drain_ms = if cancel_res.is_err() { 1_000 } else { 550 };
                            if total_filled <= 1e-12 {
                                let drain_end = Instant::now() + Duration::from_millis(drain_ms);
                                while total_filled <= 1e-12 {
                                    let rem = drain_end.saturating_duration_since(Instant::now());
                                    if rem.is_zero() {
                                        break;
                                    }
                                    match tokio::time::timeout(rem, fill_rx.recv()).await {
                                        Ok(Some(f)) => {
                                            if f.trade_id.is_empty() || seen_tids.insert(f.trade_id.clone()) {
                                                if f.qty_delta > 1e-12 && f.price > 0.0 {
                                                    total_filled += f.qty_delta;
                                                    px_notional += f.qty_delta * f.price;
                                                    last_fill_ts = f.recv_ts_us.max(last_fill_ts);
                                                }
                                            }
                                            tokio::time::sleep(Duration::from_millis(30)).await;
                                            drain_fills(&mut fill_rx, &mut total_filled, &mut px_notional, &mut last_fill_ts, &mut seen_tids);
                                            break;
                                        }
                                        _ => break,
                                    }
                                }
                            } else {
                                tokio::time::sleep(Duration::from_millis(350)).await;
                            }
                            drain_fills(&mut fill_rx, &mut total_filled, &mut px_notional, &mut last_fill_ts, &mut seen_tids);
                            if total_filled > 1e-12 {
                                self.active_maker.lock().take();
                                return Some(MakerFillResult {
                                    filled_qty: total_filled,
                                    avg_px: px_notional / total_filled,
                                    last_fill_ts,
                                    late_fill_handle: None,
                                });
                            }
                            match leader_action {
                                LeaderMakerAction::ToxicPull => {
                                    let can_repost = !stop_now
                                        && leader_requotes_used < CARRY_MAKER_MAX_LEADER_REQUOTES
                                        && Instant::now() + Duration::from_millis(toxic_settle_ms + 1500) < deadline;
                                    info!(
                                        "[CARRY-MAKER-TOXIC-PULL] {} {} {} cancelled ALO on Binance adverse move {:+.2}bp ({:.6}->{:.6}, age={}ms, repost={})",
                                        symbol,
                                        v1,
                                        side1,
                                        leader_adv_bps,
                                        bn_anchor_mid.unwrap_or(0.0),
                                        leader_live_mid,
                                        placed_at.elapsed().as_millis(),
                                        can_repost
                                    );
                                    if can_repost {
                                        leader_requotes_used += 1;
                                        // Keep `active_maker` registered throughout `toxic_settle_ms` so any late
                                        // cancel-race fill arriving during settle is caught in 0ms instead of dropped!
                                        let settle_end = Instant::now() + Duration::from_millis(toxic_settle_ms);
                                        while total_filled <= 1e-12 {
                                            let rem = settle_end.saturating_duration_since(Instant::now());
                                            if rem.is_zero() {
                                                break;
                                            }
                                            match tokio::time::timeout(rem, fill_rx.recv()).await {
                                                Ok(Some(f)) => {
                                                    if f.trade_id.is_empty() || seen_tids.insert(f.trade_id.clone()) {
                                                        if f.qty_delta > 1e-12 && f.price > 0.0 {
                                                            total_filled += f.qty_delta;
                                                            px_notional += f.qty_delta * f.price;
                                                            last_fill_ts = f.recv_ts_us.max(last_fill_ts);
                                                        }
                                                    }
                                                    tokio::time::sleep(Duration::from_millis(30)).await;
                                                    drain_fills(&mut fill_rx, &mut total_filled, &mut px_notional, &mut last_fill_ts, &mut seen_tids);
                                                    break;
                                                }
                                                _ => break,
                                            }
                                        }
                                        drain_fills(&mut fill_rx, &mut total_filled, &mut px_notional, &mut last_fill_ts, &mut seen_tids);
                                        if total_filled > 1e-12 {
                                            warn!(
                                                "[CARRY-MAKER-CANCEL-RACE-FILL] {} {} {} caught late cancel-race fill {:.6} during toxic settle — hedging immediately!",
                                                symbol, v1, side1, total_filled
                                            );
                                            self.active_maker.lock().take();
                                            return Some(MakerFillResult {
                                                filled_qty: total_filled,
                                                avg_px: px_notional / total_filled,
                                                last_fill_ts,
                                                late_fill_handle: None,
                                            });
                                        }
                                        need_requote = true;
                                    }
                                }
                                LeaderMakerAction::FastChase => {
                                    leader_requotes_used += 1;
                                    info!(
                                        "[CARRY-MAKER-FAST-CHASE] {} {} {} requoting ALO on favorable Binance move {:+.2}bp (age={}ms, used={}/{})",
                                        symbol,
                                        v1,
                                        side1,
                                        -leader_adv_bps,
                                        placed_at.elapsed().as_millis(),
                                        leader_requotes_used,
                                        CARRY_MAKER_MAX_LEADER_REQUOTES
                                    );
                                    if !stop_now {
                                        need_requote = true;
                                    }
                                }
                                LeaderMakerAction::Hold => {
                                    if drift_requote && !stop_now && !adverse_abort {
                                        need_requote = true;
                                    }
                                }
                            }
                            self.active_maker.lock().take();
                            let (pos_now, v1_lf) = {
                                let rm = self.risk.lock();
                                (rm.position(v1, symbol), rm.last_fill_ts(v1, symbol))
                            };
                            if let Some(rec_qty) = detect_missed_maker_fill_from_risk_delta(
                                pos_before_attempt,
                                pos_now,
                                v1_lf,
                                attempt_start_us,
                                side1,
                                qty,
                                spec1.min_base,
                            ) {
                                warn!(
                                    "[CARRY-MAKER-POS-DELTA-RECOVER] {} {} {} detected late cancel-race fill via risk delta ({:.6} -> {:.6}, recovered={:.6}) — hedging immediately!",
                                    symbol, v1, side1, pos_before_attempt, pos_now, rec_qty
                                );
                                return Some(MakerFillResult {
                                    filled_qty: rec_qty,
                                    avg_px: quote_px,
                                    last_fill_ts: v1_lf.max(now_us()),
                                    late_fill_handle: None,
                                });
                            }
                            break;
                        }
                    }
                }
            }

            if !need_requote {
                break;
            }
        }

        self.active_maker.lock().take();
        if total_filled > 1e-12 {
            Some(MakerFillResult {
                filled_qty: total_filled,
                avg_px: px_notional / total_filled,
                last_fill_ts,
                late_fill_handle: None,
            })
        } else {
            None
        }
    }

    /// Execute paired Carry entry:
    /// - When `maker_exec_enabled`: passive ALO Maker on non-Lighter leg -> immediate 1-shot Taker IOC hedge on partner leg!
    /// - Otherwise: paired IOC entry (non-Lighter / slow EntropyIo leg FIRST -> partner leg IMMEDIATELY).
    async fn open_carry_position(&self, q: &CarryCandidateQuote, target_notional: f64) -> bool {
        let (Some(adp_s), Some(adp_l)) = (
            self.adapters.get(&q.short_venue).cloned(),
            self.adapters.get(&q.long_venue).cloned(),
        ) else {
            return false;
        };
        if !adp_s.is_ready_to_trade() || !adp_l.is_ready_to_trade() {
            debug!(
                "[CARRY] adapters not ready for {} ({}/{})",
                q.symbol, q.short_venue, q.long_venue
            );
            return false;
        }
        let (Some(spec_s), Some(spec_l)) = (
            self.specs.read().get(&(q.short_venue, q.symbol.clone())).cloned(),
            self.specs.read().get(&(q.long_venue, q.symbol.clone())).cloned(),
        ) else {
            return false;
        };
        let (bbo_s, bbo_l, s_impact_bps, l_impact_bps) = {
            let books = self.books.read();
            let Some(sb) = books
                .get(&(q.short_venue, q.symbol.clone()))
                .filter(|b| b.is_fresh(self.book_stale_ms))
            else {
                return false;
            };
            let Some(lb) = books
                .get(&(q.long_venue, q.symbol.clone()))
                .filter(|b| b.is_fresh(self.book_stale_ms))
            else {
                return false;
            };
            let (Some(bs), Some(bl)) = (sb.bbo(), lb.bbo()) else {
                return false;
            };
            let si = sb
                .estimate_taker_vwap(Side::Sell, target_notional)
                .map(|(_, imp)| imp)
                .unwrap_or(25.0);
            let li = lb
                .estimate_taker_vwap(Side::Buy, target_notional)
                .map(|(_, imp)| imp)
                .unwrap_or(25.0);
            (bs, bl, si, li)
        };

        let ref_px = 0.5 * (bbo_s.mid + bbo_l.mid);
        let Some(qty) = compute_common_qty(target_notional, ref_px, &spec_s, &spec_l) else {
            warn!("[CARRY] {} unable to compute valid common qty", q.symbol);
            return false;
        };

        let maker_choice = if self.cfg.maker_exec_enabled {
            choose_maker_leg_with_impact(
                q.short_venue,
                q.long_venue,
                spec_s.maker_fee_bps,
                spec_s.taker_fee_bps,
                spec_l.maker_fee_bps,
                spec_l.taker_fee_bps,
                bbo_s.spread_bps,
                bbo_l.spread_bps,
                s_impact_bps,
                l_impact_bps,
            )
            .filter(|&is_short| {
                if is_short {
                    adp_s.supports_maker()
                } else {
                    adp_l.supports_maker()
                }
            })
        } else {
            None
        };

        let use_maker = maker_choice.is_some();
        let short_first = maker_choice
            .unwrap_or_else(|| prefer_short_leg_first(q.short_venue, q.long_venue));
        let (v1, side1, adp1, spec1, px1_ref, v2, side2, adp2, spec2, px2_ref) = if short_first {
            (
                q.short_venue,
                Side::Sell,
                adp_s,
                spec_s,
                bbo_s.bid_px,
                q.long_venue,
                Side::Buy,
                adp_l,
                spec_l,
                bbo_l.ask_px,
            )
        } else {
            (
                q.long_venue,
                Side::Buy,
                adp_l,
                spec_l,
                bbo_l.ask_px,
                q.short_venue,
                Side::Sell,
                adp_s,
                spec_s,
                bbo_s.bid_px,
            )
        };

        let slip = self.cfg.slippage_bps / 1e4;
        let usdt_fx = *self.usdt_usd_rate.lock();

        info!(
            "[CARRY-OPEN-START] {} mode={} qty={:.6} (~${:.0}/leg) | SHORT {} / LONG {} | live={:+.1}% hist={:+.1}% basis={:+.1}bp fee_rt={:.1}bp score={:+.1}%",
            q.symbol,
            if use_maker { "MAKER+HEDGE" } else { "TAKER" },
            qty,
            qty * ref_px,
            q.short_venue,
            q.long_venue,
            q.live_apr_pct,
            q.hist_apr_pct,
            q.entry_basis_bps,
            q.roundtrip_fee_bps,
            q.score_apr_pct
        );

        let open_min_basis = -q.max_adverse_basis_bps.max(0.0);
        let open_target_basis = (open_min_basis + 1.0).min(1.0);
        let min_hedge_notional = spec2.min_notional.max(10.0) * 1.25;
        // Pre-warm Lighter nonce BEFORE resting Maker so post-fill hedging has 0ms nonce latency!
        if use_maker && is_lighter_venue(v2) {
            adp2.sync_nonce_before_hedge().await;
        }
        let (mut filled1, mut px1, fill_ts1, leg1_was_maker, mut late_fill_handle) = if use_maker {
            match self
                .execute_maker_leg(
                    &q.symbol,
                    v1,
                    side1,
                    &adp1,
                    &spec1,
                    v2,
                    side2,
                    qty,
                    false,
                    min_hedge_notional,
                    MakerBasisGuard::Open {
                        min_entry_basis_bps: open_min_basis,
                        target_entry_basis_bps: open_target_basis,
                    },
                    usdt_fx,
                )
                .await
            {
                Some(res) => (
                    res.filled_qty,
                    res.avg_px,
                    res.last_fill_ts,
                    true,
                    res.late_fill_handle,
                ),
                None => {
                    // Positive-basis windfall fallback: if live crossing basis STILL exceeds full
                    // dual-Taker round-trip fees + configured buffer (e.g. +23bp vs 9bp fee) with
                    // tight spreads & ample depth, capture it via Taker IOC instead of letting it escape!
                    let fallback_ok = if !self.is_shutdown()
                        && !self.emergency_preempt.load(Ordering::SeqCst)
                        && self.cfg.maker_open_taker_fallback_buffer_bps >= 0.0
                    {
                        let fx_now = *self.usdt_usd_rate.lock();
                        let books = self.books.read();
                        let sb_opt = books
                            .get(&(q.short_venue, q.symbol.clone()))
                            .filter(|b| b.is_fresh(self.book_stale_ms));
                        let lb_opt = books
                            .get(&(q.long_venue, q.symbol.clone()))
                            .filter(|b| b.is_fresh(self.book_stale_ms));
                        match (sb_opt, lb_opt) {
                            (Some(sb), Some(lb)) => match (sb.bbo(), lb.bbo()) {
                                (Some(sbbo), Some(lbbo)) => {
                                    let s_usd = venue_price_to_usd(q.short_venue, sbbo.bid_px, fx_now);
                                    let l_usd = venue_price_to_usd(q.long_venue, lbbo.ask_px, fx_now);
                                    let (s_tf, l_tf) = if short_first {
                                        (spec1.taker_fee_bps, spec2.taker_fee_bps)
                                    } else {
                                        (spec2.taker_fee_bps, spec1.taker_fee_bps)
                                    };
                                    let depth_ok = sb.top_bid_depth_usd(3) >= target_notional * 1.15
                                        && lb.top_ask_depth_usd(3) >= target_notional * 1.15;
                                    let basis_ok = should_fallback_to_taker_open(
                                        s_usd,
                                        l_usd,
                                        s_tf,
                                        l_tf,
                                        sbbo.spread_bps,
                                        lbbo.spread_bps,
                                        self.cfg.max_leg_spread_bps,
                                        self.cfg.maker_open_taker_fallback_buffer_bps,
                                    );
                                    if depth_ok && basis_ok {
                                        let px1_fb = if short_first { sbbo.bid_px } else { lbbo.ask_px };
                                        let live_b = (s_usd / l_usd - 1.0) * 1e4;
                                        let rt_tf = 2.0 * (s_tf + l_tf);
                                        Some((px1_fb, live_b, rt_tf))
                                    } else {
                                        None
                                    }
                                }
                                _ => None,
                            },
                            _ => None,
                        }
                    } else {
                        None
                    };

                    if let Some((px1_fb, live_b, rt_tf)) = fallback_ok {
                        if self.basis_observer.is_some() {
                            self.observe_entry_decision_point(
                                EntryDecisionPoint::PreTakerFallback,
                                q,
                                false,
                                target_notional,
                                None,
                                usdt_fx,
                                None,
                            );
                        }
                        info!(
                            "[CARRY-MAKER-OPEN-FALLBACK-TAKER] {} unfilled on Maker after {}s, live Taker basis {:+.1}bp >= rt_taker_fee {:.1}bp + {:.1}bp -> taking windfall!",
                            q.symbol,
                            self.cfg.maker_wait_secs,
                            live_b,
                            rt_tf,
                            self.cfg.maker_open_taker_fallback_buffer_bps
                        );
                        let lim1 = match side1 {
                            Side::Buy => spec1.round_price(px1_fb * (1.0 + slip), true),
                            Side::Sell => spec1.round_price(px1_fb * (1.0 - slip), false),
                        };
                        let out1 = adp1
                            .send_taker_ioc(TakerOrderReq {
                                symbol: q.symbol.clone(),
                                side: side1,
                                qty,
                                limit_px: lim1,
                                reduce_only: false,
                                client_order_id: self.next_cloid(v1),
                                is_hedge_priority: false,
                            })
                            .await;
                        self.record_non_ws_taker_fill(v1, &q.symbol, side1, out1.filled_qty);
                        if out1.filled_qty <= 1e-12 || out1.unresolved {
                            warn!(
                                "[CARRY-OPEN-ABORT] {} fallback taker leg1 {} {} failed/unfilled (filled={:.6} unres={} err={:?})",
                                q.symbol, v1, side1, out1.filled_qty, out1.unresolved, out1.err
                            );
                            return false;
                        }
                        (
                            out1.filled_qty,
                            out1.avg_px.unwrap_or(px1_fb),
                            out1.fill_ts_us,
                            false,
                            None,
                        )
                    } else {
                        let skip_key = (q.symbol.clone(), q.short_venue, q.long_venue);
                        let streak = {
                            let mut streaks = self.maker_open_skip_streaks.lock();
                            let entry = streaks.entry(skip_key).or_insert((0, 0));
                            entry.0 = entry.0.saturating_add(1);
                            entry.1 = now_us();
                            entry.0
                        };
                        if self.cfg.maker_skip_cooldown_streak > 0
                            && self.cfg.maker_skip_cooldown_secs > 0
                            && streak >= self.cfg.maker_skip_cooldown_streak
                        {
                            info!(
                                "[CARRY-MAKER-COOLDOWN] {} ({}->{}) {} consecutive Maker open skips — cooling down for {}s",
                                q.symbol,
                                q.short_venue,
                                q.long_venue,
                                streak,
                                self.cfg.maker_skip_cooldown_secs
                            );
                        } else {
                            info!(
                                "[CARRY-MAKER-OPEN-SKIP] {} leg1 {} {} unfilled within {}s (streak={}/{}) — skipping cleanly (0 fee)",
                                q.symbol,
                                v1,
                                side1,
                                self.cfg.maker_wait_secs,
                                streak,
                                self.cfg.maker_skip_cooldown_streak
                            );
                        }
                        return false;
                    }
                }
            }
        } else {
            let lim1 = match side1 {
                Side::Buy => spec1.round_price(px1_ref * (1.0 + slip), true),
                Side::Sell => spec1.round_price(px1_ref * (1.0 - slip), false),
            };
            let out1 = adp1
                .send_taker_ioc(TakerOrderReq {
                    symbol: q.symbol.clone(),
                    side: side1,
                    qty,
                    limit_px: lim1,
                    reduce_only: false,
                    client_order_id: self.next_cloid(v1),
                    is_hedge_priority: false,
                })
                .await;
            self.record_non_ws_taker_fill(v1, &q.symbol, side1, out1.filled_qty);

            if out1.filled_qty <= 1e-12 || out1.unresolved {
                warn!(
                    "[CARRY-OPEN-ABORT] {} leg1 {} {} failed/unfilled (filled={:.6} unres={} err={:?})",
                    q.symbol, v1, side1, out1.filled_qty, out1.unresolved, out1.err
                );
                return false;
            }
            (
                out1.filled_qty,
                out1.avg_px.unwrap_or(px1_ref),
                out1.fill_ts_us,
                false,
                None,
            )
        };

        // Record read-only FirstLegFilled observation (profitability check NEVER blocks hedging, §03!)
        if self.basis_observer.is_some() {
            self.observe_entry_decision_point(
                EntryDecisionPoint::FirstLegFilled,
                q,
                false,
                target_notional,
                None,
                usdt_fx,
                Some(FirstLegFillContext {
                    matched_qty: 0.0,
                    unhedged_exposure_qty: filled1,
                    reserved_hedge_budget_usd: filled1 * px1,
                }),
            );
        }

        // Refresh live partner BBO right before firing the hedge leg (especially important after Maker wait!)
        let px2_live = self
            .books
            .read()
            .get(&(v2, q.symbol.clone()))
            .and_then(|b| b.bbo())
            .map(|b| match side2 {
                Side::Buy => b.ask_px,
                Side::Sell => b.bid_px,
            })
            .filter(|&p| p > 0.0)
            .unwrap_or(px2_ref);

        let qty2 = spec2.floor_qty(filled1);
        let lim2 = match side2 {
            Side::Buy => spec2.round_price(px2_live * (1.0 + slip * 1.5), true),
            Side::Sell => spec2.round_price(px2_live * (1.0 - slip * 1.5), false),
        };
        // Venues like Hyperliquid validate `qty * limit_px >= $10` (a Sell IOC with `-slip` can dip under
        // $10 even when `qty * mid >= $10`!). Validate against `min(px2_live, lim2)` with a 5% buffer.
        let worst_px2 = px2_live.min(lim2);
        let hedge_too_small =
            qty2 < spec2.min_base || qty2 * worst_px2 < spec2.min_notional.max(10.0) * 1.05;
        if hedge_too_small {
            if let Some(lh) = late_fill_handle.take() {
                if let Ok((extra_q, extra_ntl)) = lh.await {
                    if extra_q > 1e-12 {
                        let prev_ntl = filled1 * px1;
                        filled1 += extra_q;
                        px1 = (prev_ntl + extra_ntl) / filled1;
                    }
                }
            }
            warn!(
                "[CARRY-OPEN-DUST-ROLLBACK] {} leg1 filled {:.6} (worst_ntl=${:.2} < ${:.2}) below {} min_notional/min_base — rolling back",
                q.symbol,
                filled1,
                qty2 * worst_px2,
                spec2.min_notional.max(10.0) * 1.05,
                v2
            );
            let rb_side = side1.opposite();
            let rb_lim = match rb_side {
                Side::Buy => spec1.round_price(px1 * (1.0 + slip * 2.5), true),
                Side::Sell => spec1.round_price(px1 * (1.0 - slip * 2.5), false),
            };
            let rb_dust = adp1
                .send_taker_ioc(TakerOrderReq {
                    symbol: q.symbol.clone(),
                    side: rb_side,
                    qty: spec1.floor_qty(filled1),
                    limit_px: rb_lim,
                    reduce_only: true,
                    client_order_id: self.next_cloid(v1),
                    is_hedge_priority: true,
                })
                .await;
            self.record_non_ws_taker_fill(v1, &q.symbol, rb_side, rb_dust.filled_qty);
            return false;
        }

        // Proactively refresh Lighter nonce (~15ms read-only GET) before firing hedge so shared-key
        // writes by co-located perp-vol-rs never trigger a ~390ms `21104 invalid nonce` retry stall!
        if is_lighter_venue(v2) {
            adp2.sync_nonce_before_hedge().await;
        }

        // Immediately execute Leg 2 for exact matched qty
        let out2 = adp2
            .send_taker_ioc(TakerOrderReq {
                symbol: q.symbol.clone(),
                side: side2,
                qty: qty2,
                limit_px: lim2,
                reduce_only: false,
                client_order_id: self.next_cloid(v2),
                is_hedge_priority: true,
            })
            .await;
        self.record_non_ws_taker_fill(v2, &q.symbol, side2, out2.filled_qty);

        // Collect any race fills that sneaked in during our parallel async cancel on Leg 1
        // (guaranteed to clear `active_maker` before open_carry_position returns).
        if let Some(lh) = late_fill_handle.take() {
            if let Ok((extra_q, extra_ntl)) = lh.await {
                if extra_q > 1e-12 {
                    info!(
                        "[CARRY-MAKER-LATE-FILL] {} open leg1 {} +{:.6} filled during async cancel — catching up hedge",
                        q.symbol, v1, extra_q
                    );
                    let prev_ntl = filled1 * px1;
                    filled1 += extra_q;
                    px1 = (prev_ntl + extra_ntl) / filled1;
                }
            }
        }

        if out2.filled_qty <= 1e-12 {
            if out2.unresolved {
                error!(
                    "[CARRY-UNRESOLVED] {} leg2 {} {} timed out after leg1 filled {:.6} — deferring to chain reconcile!",
                    q.symbol, v2, side2, filled1
                );
                return false;
            }
            // Safe atomic rollback of Leg 1!
            error!(
                "[CARRY-ROLLBACK] {} leg2 {} {} rejected ({:?}) — rolling back leg1 {:.6} on {}!",
                q.symbol, v2, side2, out2.err, filled1, v1
            );
            let rb_side = side1.opposite();
            let rb_lim = match rb_side {
                Side::Buy => spec1.round_price(px1 * (1.0 + slip * 2.5), true),
                Side::Sell => spec1.round_price(px1 * (1.0 - slip * 2.5), false),
            };
            let rb = adp1
                .send_taker_ioc(TakerOrderReq {
                    symbol: q.symbol.clone(),
                    side: rb_side,
                    qty: spec1.floor_qty(filled1),
                    limit_px: rb_lim,
                    reduce_only: true,
                    client_order_id: self.next_cloid(v1),
                    is_hedge_priority: true,
                })
                .await;
            self.record_non_ws_taker_fill(v1, &q.symbol, rb_side, rb.filled_qty);
            warn!(
                "[CARRY-ROLLBACK-DONE] {} rollback {} filled={:.6} err={:?}",
                q.symbol, v1, rb.filled_qty, rb.err
            );
            self.risk.lock().pause_symbol(&q.symbol, 600);
            return false;
        }

        // Handle partial Leg 2 fill safely: retry remaining hedge once, then roll back any unmatched excess on Leg 1!
        let mut total_filled2 = out2.filled_qty;
        let mut px2_ntl = out2.filled_qty * out2.avg_px.unwrap_or(px2_live);
        let mut fill_ts2 = out2.fill_ts_us;
        let mut ack_ts2 = out2.ack_ts_us;
        let mut eff_filled1 = filled1;

        let rem_unhedged = (filled1 - total_filled2).max(0.0);
        if rem_unhedged >= spec2.min_base
            && rem_unhedged * px2_live >= spec2.min_notional.max(10.0) * 1.05
        {
            warn!(
                "[CARRY-OPEN-PARTIAL-HEDGE] {} leg2 {} filled {:.6}/{:.6} — retrying remaining {:.6}!",
                q.symbol, v2, total_filled2, filled1, rem_unhedged
            );
            if is_lighter_venue(v2) {
                adp2.sync_nonce_before_hedge().await;
            }
            let px2_retry = self
                .books
                .read()
                .get(&(v2, q.symbol.clone()))
                .and_then(|b| b.bbo())
                .map(|b| match side2 {
                    Side::Buy => b.ask_px,
                    Side::Sell => b.bid_px,
                })
                .filter(|&p| p > 0.0)
                .unwrap_or(px2_live);
            let lim2_r = match side2 {
                Side::Buy => spec2.round_price(px2_retry * (1.0 + slip * 2.5), true),
                Side::Sell => spec2.round_price(px2_retry * (1.0 - slip * 2.5), false),
            };
            let out2_r = adp2
                .send_taker_ioc(TakerOrderReq {
                    symbol: q.symbol.clone(),
                    side: side2,
                    qty: spec2.floor_qty(rem_unhedged),
                    limit_px: lim2_r,
                    reduce_only: false,
                    client_order_id: self.next_cloid(v2),
                    is_hedge_priority: true,
                })
                .await;
            self.record_non_ws_taker_fill(v2, &q.symbol, side2, out2_r.filled_qty);
            if out2_r.filled_qty > 1e-12 {
                total_filled2 += out2_r.filled_qty;
                px2_ntl += out2_r.filled_qty * out2_r.avg_px.unwrap_or(px2_retry);
                fill_ts2 = out2_r.fill_ts_us.max(fill_ts2);
                ack_ts2 = out2_r.ack_ts_us.max(ack_ts2);
            }
        }
        let still_excess = (filled1 - total_filled2).max(0.0);
        if still_excess >= spec1.min_base && still_excess * px1 >= 5.0 {
            warn!(
                "[CARRY-OPEN-PARTIAL-ROLLBACK] {} leg2 still short {:.6} — trimming excess on {}!",
                q.symbol, still_excess, v1
            );
            let rb_side = side1.opposite();
            let rb_lim = match rb_side {
                Side::Buy => spec1.round_price(px1 * (1.0 + slip * 2.5), true),
                Side::Sell => spec1.round_price(px1 * (1.0 - slip * 2.5), false),
            };
            let rb = adp1
                .send_taker_ioc(TakerOrderReq {
                    symbol: q.symbol.clone(),
                    side: rb_side,
                    qty: spec1.floor_qty(still_excess),
                    limit_px: rb_lim,
                    reduce_only: true,
                    client_order_id: self.next_cloid(v1),
                    is_hedge_priority: true,
                })
                .await;
            self.record_non_ws_taker_fill(v1, &q.symbol, rb_side, rb.filled_qty);
            eff_filled1 = (filled1 - rb.filled_qty).max(total_filled2);
        }

        let matched_qty = eff_filled1.min(total_filled2);
        let px2 = if total_filled2 > 1e-12 {
            px2_ntl / total_filled2
        } else {
            px2_live
        };
        let (short_px, long_px) = if short_first { (px1, px2) } else { (px2, px1) };
        let usdt_fx_now = *self.usdt_usd_rate.lock();
        let short_usd = venue_price_to_usd(q.short_venue, short_px, usdt_fx_now);
        let long_usd = venue_price_to_usd(q.long_venue, long_px, usdt_fx_now);
        let actual_basis_bps = (short_usd / long_usd - 1.0) * 1e4;
        let notional = matched_qty * 0.5 * (short_usd + long_usd);
        let now = now_us();

        // Record trade telemetry with accurate Maker vs Taker fee rates
        let leg1_fee_bps = if leg1_was_maker {
            spec1.maker_fee_bps
        } else {
            spec1.taker_fee_bps
        };
        let fee1 = eff_filled1 * venue_price_to_usd(v1, px1, usdt_fx_now) * (leg1_fee_bps / 1e4);
        let fee2 =
            total_filled2 * venue_price_to_usd(v2, px2, usdt_fx_now) * (spec2.taker_fee_bps / 1e4);
        let net_entry_bps = actual_basis_bps - (leg1_fee_bps + spec2.taker_fee_bps);
        self.telemetry.record_trade(TradeLogRecord {
            ts_us: now,
            symbol: q.symbol.clone(),
            maker_venue: q.short_venue,
            hedge_venue: q.long_venue,
            maker_side: Side::Sell,
            hedge_side: Side::Buy,
            qty: matched_qty,
            maker_px: short_px,
            hedge_px: Some(long_px),
            maker_fee_usd: if short_first { fee1 } else { fee2 },
            hedge_fee_usd: if short_first { fee2 } else { fee1 },
            gross_edge_bps: Some(actual_basis_bps),
            net_edge_bps: Some(net_entry_bps),
            fill_recv_to_hedge_send_ms: ((out2.send_ts_us - fill_ts1).max(0) as f64) / 1000.0,
            fill_to_hedge_ack_ms: ((ack_ts2 - fill_ts1).max(0) as f64) / 1000.0,
            fill_to_hedge_done_ms: ((fill_ts2 - fill_ts1).max(0) as f64) / 1000.0,
            hedge_ok: true,
            hedge_err: Some(format!(
                "CARRY_OPEN({}) apr={:+.1}%",
                if leg1_was_maker { "maker" } else { "taker" },
                q.live_apr_pct
            )),
            realized_pnl_usd: None,
            realized_funding_usd: None,
            realized_basis_net_usd: None,
        });

        let (is_topup, tracked_pos_id, tracked_pos_ver) = {
            let mut st = self.state.lock();
            if let Some(old) = st.active_positions.iter_mut().find(|p| {
                p.symbol == q.symbol
                    && p.short_venue == q.short_venue
                    && p.long_venue == q.long_venue
            }) {
                old.ensure_identity();
                let new_qty = old.qty + matched_qty;
                if new_qty > 1e-12 {
                    old.short_entry_px =
                        (old.qty * old.short_entry_px + matched_qty * short_px) / new_qty;
                    old.long_entry_px =
                        (old.qty * old.long_entry_px + matched_qty * long_px) / new_qty;
                    old.qty = new_qty;
                    old.notional_usd += notional;
                    let s_u = venue_price_to_usd(old.short_venue, old.short_entry_px, usdt_fx_now);
                    let l_u = venue_price_to_usd(old.long_venue, old.long_entry_px, usdt_fx_now);
                    if l_u > 0.0 {
                        old.entry_basis_bps = (s_u / l_u - 1.0) * 1e4;
                    }
                    old.last_update_ts_us = now;
                    old.last_trade_ts_us = now;
                    old.last_live_apr_pct = q.live_apr_pct;
                    old.last_hist24_apr_pct = q.hist24_apr_pct;
                    old.last_hist72_apr_pct = q.hist72_apr_pct;
                    old.version = old.version.saturating_add(1);
                }
                (true, old.position_id.clone(), old.version)
            } else {
                let pid = deterministic_legacy_position_id(
                    &q.symbol,
                    q.short_venue,
                    q.long_venue,
                    now,
                );
                let pos = CarryPosition {
                    symbol: q.symbol.clone(),
                    short_venue: q.short_venue,
                    long_venue: q.long_venue,
                    qty: matched_qty,
                    notional_usd: notional,
                    short_entry_px: short_px,
                    long_entry_px: long_px,
                    entry_basis_bps: actual_basis_bps,
                    roundtrip_fee_bps: q.roundtrip_fee_bps,
                    opened_ts_us: now,
                    last_update_ts_us: now,
                    last_live_apr_pct: q.live_apr_pct,
                    last_hist24_apr_pct: q.hist24_apr_pct,
                    last_hist72_apr_pct: q.hist72_apr_pct,
                    last_exit_basis_bps: -actual_basis_bps,
                    est_cum_funding_usd: 0.0,
                    short_move_pct: 0.0,
                    min_liq_dist_pct: None,
                    min_venue_free_ratio: None,
                    stale_live_streak: 0,
                    severe_flip_streak: 0,
                    last_trade_ts_us: now,
                    position_id: pid.clone(),
                    version: 1,
                };
                st.active_positions.retain(|p| p.symbol != q.symbol);
                st.active_positions.push(pos);
                (false, pid, 1)
            }
        };
        if let Some(obs) = &self.basis_observer {
            let s_fx = if q.short_venue == VenueId::PopDex { usdt_fx_now } else { 1.0 };
            let l_fx = if q.long_venue == VenueId::PopDex { usdt_fx_now } else { 1.0 };
            let (s_fee_usd, l_fee_usd, s_is_maker, l_is_maker) = if short_first {
                (fee1, fee2, leg1_was_maker, false)
            } else {
                (fee2, fee1, false, leg1_was_maker)
            };
            let sf_in = LedgerFillInput {
                position_id: tracked_pos_id.clone(),
                account_alias: q.short_venue.account_alias().to_string(),
                venue: q.short_venue,
                market: q.symbol.clone(),
                symbol: q.symbol.clone(),
                trade_id: format!("open-s-{now}"),
                order_id: format!("open-s-{now}"),
                client_order_id: String::new(),
                side: Side::Sell,
                qty_input: FillQtyInput::Delta { qty_delta: matched_qty },
                price_quote: short_px,
                fee_quote: s_fee_usd / s_fx.max(1e-9),
                fee_source: FeeSource::Estimated,
                is_maker: s_is_maker,
                fx_to_usd: s_fx,
                fx_reliable: true,
                exchange_ts_us: now,
                recv_ts_us: now,
            };
            let lf_in = LedgerFillInput {
                position_id: tracked_pos_id.clone(),
                account_alias: q.long_venue.account_alias().to_string(),
                venue: q.long_venue,
                market: q.symbol.clone(),
                symbol: q.symbol.clone(),
                trade_id: format!("open-l-{now}"),
                order_id: format!("open-l-{now}"),
                client_order_id: String::new(),
                side: Side::Buy,
                qty_input: FillQtyInput::Delta { qty_delta: matched_qty },
                price_quote: long_px,
                fee_quote: l_fee_usd / l_fx.max(1e-9),
                fee_source: FeeSource::Estimated,
                is_maker: l_is_maker,
                fx_to_usd: l_fx,
                fx_reliable: true,
                exchange_ts_us: now,
                recv_ts_us: now,
            };
            {
                let mut led = obs.ledger.lock();
                led.register_position(
                    &tracked_pos_id,
                    &q.symbol,
                    LegContractSpec::linear_1x(q.short_venue, &q.symbol),
                    LegContractSpec::linear_1x(q.long_venue, &q.symbol),
                    false,
                );
                led.ingest_fill(sf_in.clone());
                led.ingest_fill(lf_in.clone());
            }
            obs.record_ledger_fill_event(tracked_pos_ver, q.short_venue, q.long_venue, &sf_in);
            obs.record_ledger_fill_event(tracked_pos_ver, q.short_venue, q.long_venue, &lf_in);
            let mode = if leg1_was_maker {
                ExecMode::MakerHedge
            } else {
                ExecMode::DualTaker
            };
            let drift_bps = q.entry_basis_bps - actual_basis_bps;
            let hedge_ms = ((fill_ts2 - fill_ts1).max(0) as f64) / 1000.0;
            obs.exec_stats.lock().record_attempt(
                &q.symbol,
                q.short_venue,
                q.long_venue,
                mode,
                true,
                Some(drift_bps),
                Some(hedge_ms),
                None,
            );
        }
        self.maker_open_skip_streaks
            .lock()
            .remove(&(q.symbol.clone(), q.short_venue, q.long_venue));
        let action_tag = if is_topup { "[CARRY-TOPUP-OK]" } else { "[CARRY-OPEN-OK]" };
        let tg_title = if is_topup { "🟢 [套利加仓补齐]" } else { "🟢 [套利开仓]" };
        info!(
            "{} {} mode={} qty={:.6} (${:.1}/leg) | SHORT {} @ {:.5} / LONG {} @ {:.5} | entry_basis={:+.2}bp net_entry={:+.2}bp | live_apr={:+.1}%",
            action_tag,
            q.symbol,
            if leg1_was_maker { "MAKER+HEDGE" } else { "TAKER" },
            matched_qty,
            notional,
            q.short_venue,
            short_px,
            q.long_venue,
            long_px,
            actual_basis_bps,
            net_entry_bps,
            q.live_apr_pct
        );
        self.telemetry.notify_telegram_key(
            "arb.carry_open",
            format!(
                "{} {} ${:.0}/腿 ({})\n空 {} @ {:.5} / 多 {} @ {:.5}\n入场基差 {:+.1}bp (净 {:+.1}bp) · 实时 APR {:+.1}%",
                tg_title,
                q.symbol,
                notional,
                if leg1_was_maker { "Maker+Hedge" } else { "Taker" },
                q.short_venue,
                short_px,
                q.long_venue,
                long_px,
                actual_basis_bps,
                net_entry_bps,
                q.live_apr_pct
            ),
        );
        true
    }

    /// Returns `true` when `pos` was fully closed/removed from `active_positions` (freeing its slot).
    async fn close_carry_position(&self, pos: &CarryPosition, reason: &str) -> bool {
        self.close_carry_position_qty(pos, reason, None, None)
            .await
            .1
    }

    /// Execute full or partial carry position close. When `requested_qty` is `Some(rq)`, closes up to
    /// `rq` (floored to common step, guarding against untradeable dust remainders) and retains exact
    /// remaining inventory + proportional accrued funding in `active_positions` with bumped `version`.
    async fn close_carry_position_qty(
        &self,
        pos: &CarryPosition,
        reason: &str,
        requested_qty: Option<f64>,
        min_net_basis_override_bps: Option<f64>,
    ) -> (CloseOutcome, bool) {
        let (Some(adp_s), Some(adp_l)) = (
            self.adapters.get(&pos.short_venue).cloned(),
            self.adapters.get(&pos.long_venue).cloned(),
        ) else {
            return (CloseOutcome::NoFill, false);
        };
        let (Some(spec_s), Some(spec_l)) = (
            self.specs.read().get(&(pos.short_venue, pos.symbol.clone())).cloned(),
            self.specs.read().get(&(pos.long_venue, pos.symbol.clone())).cloned(),
        ) else {
            return (CloseOutcome::NoFill, false);
        };
        let (bbo_s, bbo_l) = {
            let books = self.books.read();
            let (Some(sb), Some(lb)) = (
                books.get(&(pos.short_venue, pos.symbol.clone())),
                books.get(&(pos.long_venue, pos.symbol.clone())),
            ) else {
                warn!("[CARRY-CLOSE] {} book blind — deferring exit", pos.symbol);
                return (CloseOutcome::NoFill, false);
            };
            let (Some(bs), Some(bl)) = (sb.bbo(), lb.bbo()) else {
                warn!("[CARRY-CLOSE] {} book blind — deferring exit", pos.symbol);
                return (CloseOutcome::NoFill, false);
            };
            (bs, bl)
        };

        // Check actual live on-chain quantities on BOTH legs independently (prevents single-leg close deadlock!)
        let (s_live, l_live) = {
            let rm = self.risk.lock();
            (
                rm.position(pos.short_venue, &pos.symbol),
                rm.position(pos.long_venue, &pos.symbol),
            )
        };
        let s_open = (-s_live).max(0.0);
        let l_open = l_live.max(0.0);
        let s_has_pos = s_open >= spec_s.min_base * 0.5 && s_open * bbo_s.mid >= 5.0;
        let l_has_pos = l_open >= spec_l.min_base * 0.5 && l_open * bbo_l.mid >= 5.0;

        // If ONLY ONE leg remains open on-chain (e.g. Leg 1 closed earlier while Leg 2 transiently failed),
        // immediately flatten that orphaned leg directly on full closes; for routine partial basis TP, abort
        // safely and let the 15s guard / reconcile resolve the single-leg desync.
        if s_has_pos != l_has_pos {
            if requested_qty.is_some() {
                warn!(
                    "[CARRY-BASIS-LIVE-ABORT] {} reason={} single-leg desync (s_open={:.6}, l_open={:.6}) — deferring to safety guard/reconcile",
                    pos.symbol, reason, s_open, l_open
                );
                return (CloseOutcome::NoFill, false);
            }
            let (ov, oside, oadp, ospec, oqty, oref) = if s_has_pos {
                (pos.short_venue, Side::Buy, &adp_s, &spec_s, spec_s.floor_qty(s_open), bbo_s.ask_px)
            } else {
                (pos.long_venue, Side::Sell, &adp_l, &spec_l, spec_l.floor_qty(l_open), bbo_l.bid_px)
            };
            if oqty >= ospec.min_base {
                warn!(
                    "[CARRY-CLOSE-ORPHAN-LEG] {} reason={} only {} open ({:.6}) — flattening orphan leg directly!",
                    pos.symbol, reason, ov, oqty
                );
                if is_lighter_venue(ov) {
                    oadp.sync_nonce_before_hedge().await;
                }
                let slip_o = (self.cfg.slippage_bps * 2.5) / 1e4;
                let olim = match oside {
                    Side::Buy => ospec.round_price(oref * (1.0 + slip_o), true),
                    Side::Sell => ospec.round_price(oref * (1.0 - slip_o), false),
                };
                let oout = oadp
                    .send_taker_ioc(TakerOrderReq {
                        symbol: pos.symbol.clone(),
                        side: oside,
                        qty: oqty,
                        limit_px: olim,
                        reduce_only: true,
                        client_order_id: self.next_cloid(ov),
                        is_hedge_priority: true,
                    })
                    .await;
                self.record_non_ws_taker_fill(ov, &pos.symbol, oside, oout.filled_qty);
                warn!(
                    "[CARRY-CLOSE-ORPHAN-DONE] {} {} filled={:.6}/{:.6} err={:?}",
                    pos.symbol, ov, oout.filled_qty, oqty, oout.err
                );
                self.telemetry.notify_telegram_key(
                    "arb.carry_orphan_close",
                    format!(
                        "⚠️ [套利孤立单腿直平] {} 原因={} | 仅 {} 在仓，已直接平仓 {:.4}/{:.4}",
                        pos.symbol, reason, ov, oout.filled_qty, oqty
                    ),
                );
                if oout.filled_qty >= oqty * 0.95 {
                    self.state
                        .lock()
                        .active_positions
                        .retain(|p| p.symbol != pos.symbol);
                    return (
                        CloseOutcome::FullyClosed {
                            matched_qty: oout.filled_qty,
                        },
                        true,
                    );
                }
                return (CloseOutcome::NoFill, false);
            } else {
                self.state
                    .lock()
                    .active_positions
                    .retain(|p| p.symbol != pos.symbol);
                return (CloseOutcome::FullyClosed { matched_qty: 0.0 }, true);
            }
        }

        let initial_pos_qty = if s_has_pos && l_has_pos {
            s_open.min(l_open)
        } else {
            pos.qty
        };
        if initial_pos_qty <= 1e-12 {
            if requested_qty.is_none() {
                self.state
                    .lock()
                    .active_positions
                    .retain(|p| p.symbol != pos.symbol);
                return (CloseOutcome::FullyClosed { matched_qty: 0.0 }, true);
            }
            return (CloseOutcome::NoFill, false);
        }

        let usdt_fx_pre = *self.usdt_usd_rate.lock();
        let ref_usd_px = 0.5
            * (venue_price_to_usd(pos.short_venue, bbo_s.mid, usdt_fx_pre)
                + venue_price_to_usd(pos.long_venue, bbo_l.mid, usdt_fx_pre));

        let qty = match requested_qty {
            Some(rq) => {
                if !rq.is_finite() || rq <= 1e-12 {
                    return (CloseOutcome::NoFill, false);
                }
                let capped = rq.min(initial_pos_qty);
                let mut q = spec_s.floor_qty(capped).min(spec_l.floor_qty(capped));
                if q < spec_s.min_base || q < spec_l.min_base {
                    return (CloseOutcome::NoFill, false);
                }
                let rem_after = (initial_pos_qty - q).max(0.0);
                let rem_notional_after = rem_after * ref_usd_px;
                let min_rem_base = spec_s.min_base.max(spec_l.min_base);
                let min_rem_notional = spec_s.min_notional.max(spec_l.min_notional).max(15.0);
                if rem_after > 1e-9
                    && (rem_after < min_rem_base || rem_notional_after < min_rem_notional)
                {
                    if rq >= initial_pos_qty * 0.90 {
                        q = spec_s
                            .floor_qty(initial_pos_qty)
                            .min(spec_l.floor_qty(initial_pos_qty));
                    } else {
                        info!(
                            "[CARRY-PARTIAL-DUST-SKIP] {} reason={} req={:.6} pos={:.6} rem_after={:.6} (${:.2}) would leave untradeable dust — skipping",
                            pos.symbol, reason, rq, initial_pos_qty, rem_after, rem_notional_after
                        );
                        return (CloseOutcome::NoFill, false);
                    }
                }
                q
            }
            None => spec_s
                .floor_qty(initial_pos_qty)
                .min(spec_l.floor_qty(initial_pos_qty)),
        };
        if qty <= 1e-12 {
            if requested_qty.is_none() {
                self.state
                    .lock()
                    .active_positions
                    .retain(|p| p.symbol != pos.symbol);
                return (CloseOutcome::FullyClosed { matched_qty: 0.0 }, true);
            }
            return (CloseOutcome::NoFill, false);
        }

        // Measure L2 close impact at the ACTUAL order slice size (`qty`) rather than full notional!
        let (s_close_impact, l_close_impact) = {
            let books = self.books.read();
            let est_s_ntl = (qty * bbo_s.mid).max(50.0);
            let est_l_ntl = (qty * bbo_l.mid).max(50.0);
            // Closing short = Buy asks; closing long = Sell bids
            let si = books
                .get(&(pos.short_venue, pos.symbol.clone()))
                .and_then(|sb| sb.estimate_taker_vwap(Side::Buy, est_s_ntl))
                .map(|(_, imp)| imp)
                .unwrap_or(25.0);
            let li = books
                .get(&(pos.long_venue, pos.symbol.clone()))
                .and_then(|lb| lb.estimate_taker_vwap(Side::Sell, est_l_ntl))
                .map(|(_, imp)| imp)
                .unwrap_or(25.0);
            (si, li)
        };

        // Emergency safety/flip exits ALWAYS use immediate dual-Taker IOC (never wait on Maker!).
        let is_emergency = is_emergency_exit_reason(reason);
        let maker_choice = if !is_emergency && self.cfg.maker_exec_enabled {
            choose_maker_leg_with_impact(
                pos.short_venue,
                pos.long_venue,
                spec_s.maker_fee_bps,
                spec_s.taker_fee_bps,
                spec_l.maker_fee_bps,
                spec_l.taker_fee_bps,
                bbo_s.spread_bps,
                bbo_l.spread_bps,
                s_close_impact,
                l_close_impact,
            )
            .filter(|&is_short| {
                if is_short {
                    adp_s.supports_maker()
                } else {
                    adp_l.supports_maker()
                }
            })
        } else {
            None
        };

        // Close chosen Maker leg (or slow EntropyIo / non-Lighter leg) first with reduce_only=true, then partner leg
        let short_first = maker_choice
            .unwrap_or_else(|| prefer_short_leg_first(pos.short_venue, pos.long_venue));
        let (v1, side1, adp1, spec1, px1_ref, v2, side2, adp2, spec2, px2_ref) = if short_first {
            (
                pos.short_venue,
                Side::Buy, // buy back short
                adp_s,
                spec_s,
                bbo_s.ask_px,
                pos.long_venue,
                Side::Sell, // sell long
                adp_l,
                spec_l,
                bbo_l.bid_px,
            )
        } else {
            (
                pos.long_venue,
                Side::Sell,
                adp_l,
                spec_l,
                bbo_l.bid_px,
                pos.short_venue,
                Side::Buy,
                adp_s,
                spec_s,
                bbo_s.ask_px,
            )
        };

        let hedge_impact_bps = if short_first { l_close_impact } else { s_close_impact };
        let held_hours_now = ((now_us() - pos.opened_ts_us).max(0) as f64) / 3_600_000_000.0;
        let est_net_basis_bps = (pos.entry_basis_bps + pos.last_exit_basis_bps) - pos.roundtrip_fee_bps;
        if should_defer_soft_close_thin_book_with_edge(
            reason,
            hedge_impact_bps,
            est_net_basis_bps,
            self.cfg.take_profit_basis_bps,
            held_hours_now,
        ) {
            info!(
                "[CARRY-CLOSE-DEFER-THIN] {} reason={} hedge_v={} l2_impact={:.1}bp net_basis={:+.1}bp — deferring soft close",
                pos.symbol, reason, v2, hedge_impact_bps, est_net_basis_bps
            );
            return (CloseOutcome::NoFill, false);
        }

        let slip = (self.cfg.slippage_bps * 1.5) / 1e4;
        let usdt_fx_start = *self.usdt_usd_rate.lock();

        let (close_basis_guard, soft_min_close_bps) =
            if allow_taker_fallback_on_close(reason, self.cfg.maker_fallback_to_taker_on_close) {
                (MakerBasisGuard::Unrestricted, f64::NEG_INFINITY)
            } else {
                let held_hours = ((now_us() - pos.opened_ts_us).max(0) as f64) / 3_600_000_000.0;
                let est_fund_bps = if pos.notional_usd > 1e-6 {
                    pos.est_cum_funding_usd / pos.notional_usd * 1e4
                } else {
                    0.0
                };
                let min_close = if reason == "basis_convergence_tp" {
                    let req_net = min_net_basis_override_bps
                        .unwrap_or(self.cfg.basis.live_exit_min_threshold_bps);
                    let min_keep_net = (req_net - 2.0).max(3.0);
                    min_keep_net + pos.roundtrip_fee_bps - pos.entry_basis_bps
                } else {
                    soft_close_min_basis_bps(&self.cfg, pos, reason, held_hours, est_fund_bps)
                };
                (
                    MakerBasisGuard::SoftClose {
                        min_close_basis_bps: min_close,
                        target_close_basis_bps: soft_close_target_basis_bps(min_close),
                    },
                    min_close,
                )
            };

        // Keep resting on tiny dust slivers (< $10 on >= $25 orders, or < spec2.min_base) while
        // firing 0ms instant hedge + parallel async cancel on every real partial fill!
        let est_order_usd = venue_price_to_usd(v1, qty * px1_ref, usdt_fx_start);
        let min_base_hedge_usd = venue_price_to_usd(v2, spec2.min_base * px2_ref, usdt_fx_start) * 1.05;
        let min_close_hedge_usd = if est_order_usd >= 25.0 {
            min_base_hedge_usd.max(10.0)
        } else {
            min_base_hedge_usd
        };

        // Pre-warm Lighter nonce BEFORE resting Maker close so post-fill hedging has 0ms nonce latency!
        if maker_choice.is_some() && is_lighter_venue(v2) {
            adp2.sync_nonce_before_hedge().await;
        }
        let maker_res = if maker_choice.is_some() {
            self.execute_maker_leg(
                &pos.symbol,
                v1,
                side1,
                &adp1,
                &spec1,
                v2,
                side2,
                qty,
                true,
                min_close_hedge_usd,
                close_basis_guard,
                usdt_fx_start,
            )
            .await
        } else {
            None
        };

        let (mut filled1, mut px1, fill_ts1, leg1_was_maker, mut late_fill_handle) = match maker_res {
            Some(res) => (
                res.filled_qty,
                res.avg_px,
                res.last_fill_ts,
                true,
                res.late_fill_handle,
            ),
            None => {
                if !is_emergency && self.emergency_preempt.load(Ordering::SeqCst) {
                    info!(
                        "[CARRY-MAKER-CLOSE-PREEMPTED] {} reason={} yielding action lock to emergency protection",
                        pos.symbol, reason
                    );
                    return (CloseOutcome::NoFill, false);
                }
                if maker_choice.is_some()
                    && !allow_taker_fallback_on_close(reason, self.cfg.maker_fallback_to_taker_on_close)
                {
                    info!(
                        "[CARRY-MAKER-CLOSE-RETRY] {} reason={} leg1 {} unfilled on Maker (non-liquidation exit waits for tight basis) — will retry next scan",
                        pos.symbol, reason, v1
                    );
                    return (CloseOutcome::NoFill, false);
                }
                // Even for Taker-only pairs (maker_choice == None), non-liquidation exits MUST wait
                // for live exit basis to converge within `soft_min_close_bps` instead of dumping wide!
                if !is_emergency {
                    let s_usd = venue_price_to_usd(pos.short_venue, bbo_s.ask_px, usdt_fx_start);
                    let l_usd = venue_price_to_usd(pos.long_venue, bbo_l.bid_px, usdt_fx_start);
                    let live_taker_exit_basis = if s_usd > 1e-12 {
                        (l_usd - s_usd) / s_usd * 1e4
                    } else {
                        f64::NAN
                    };
                    if should_defer_taker_close_wide_basis(
                        reason,
                        live_taker_exit_basis,
                        soft_min_close_bps,
                    ) {
                        info!(
                            "[CARRY-CLOSE-DEFER-BASIS] {} reason={} live_taker_exit_basis={:+.2}bp < floor={:+.2}bp — waiting for basis to narrow",
                            pos.symbol, reason, live_taker_exit_basis, soft_min_close_bps
                        );
                        return (CloseOutcome::NoFill, false);
                    }
                }
                let px1_live = self
                    .books
                    .read()
                    .get(&(v1, pos.symbol.clone()))
                    .and_then(|b| b.bbo())
                    .map(|b| match side1 {
                        Side::Buy => b.ask_px,
                        Side::Sell => b.bid_px,
                    })
                    .filter(|&p| p > 0.0)
                    .unwrap_or(px1_ref);
                let lim1 = match side1 {
                    Side::Buy => spec1.round_price(px1_live * (1.0 + slip), true),
                    Side::Sell => spec1.round_price(px1_live * (1.0 - slip), false),
                };
                let out1 = adp1
                    .send_taker_ioc(TakerOrderReq {
                        symbol: pos.symbol.clone(),
                        side: side1,
                        qty,
                        limit_px: lim1,
                        reduce_only: true,
                        client_order_id: self.next_cloid(v1),
                        is_hedge_priority: true,
                    })
                    .await;
                self.record_non_ws_taker_fill(v1, &pos.symbol, side1, out1.filled_qty);
                if out1.filled_qty <= 1e-12 {
                    warn!(
                        "[CARRY-CLOSE-RETRY] {} leg1 {} {} unfilled (err={:?}) — will retry next scan",
                        pos.symbol, v1, side1, out1.err
                    );
                    return (CloseOutcome::NoFill, false);
                }
                (
                    out1.filled_qty,
                    out1.avg_px.unwrap_or(px1_live),
                    out1.fill_ts_us,
                    false,
                    None,
                )
            }
        };

        // Retry Leg 2 close up to 3 times with widening slippage so transient 429/thin-book never leaves Leg 2 naked!
        let qty2_target = spec2.floor_qty(filled1);
        let mut total_filled2 = 0.0f64;
        let mut px2_ntl = 0.0f64;
        let mut send_ts2 = now_us();
        let mut ack_ts2 = send_ts2;
        let mut fill_ts2 = send_ts2;
        let mut last_px2_live = px2_ref;
        let slip_mults = [1.5f64, 2.5, 3.5];
        let backoffs_ms = [0u64, 350, 800];
        for (attempt, (&sm, &bo)) in slip_mults.iter().zip(backoffs_ms.iter()).enumerate() {
            let rem2 = spec2.floor_qty((qty2_target - total_filled2).max(0.0));
            if rem2 < spec2.min_base || total_filled2 >= qty2_target * 0.98 {
                break;
            }
            if bo > 0 {
                tokio::time::sleep(Duration::from_millis(bo)).await;
            }
            if is_lighter_venue(v2) {
                adp2.sync_nonce_before_hedge().await;
            }
            let px2_live = self
                .books
                .read()
                .get(&(v2, pos.symbol.clone()))
                .and_then(|b| b.bbo())
                .map(|b| match side2 {
                    Side::Buy => b.ask_px,
                    Side::Sell => b.bid_px,
                })
                .filter(|&p| p > 0.0)
                .unwrap_or(last_px2_live);
            last_px2_live = px2_live;
            let lim2 = match side2 {
                Side::Buy => spec2.round_price(px2_live * (1.0 + slip * sm), true),
                Side::Sell => spec2.round_price(px2_live * (1.0 - slip * sm), false),
            };
            let out2 = adp2
                .send_taker_ioc(TakerOrderReq {
                    symbol: pos.symbol.clone(),
                    side: side2,
                    qty: rem2,
                    limit_px: lim2,
                    reduce_only: true,
                    client_order_id: self.next_cloid(v2),
                    is_hedge_priority: true,
                })
                .await;
            self.record_non_ws_taker_fill(v2, &pos.symbol, side2, out2.filled_qty);
            if attempt == 0 {
                send_ts2 = out2.send_ts_us;
            }
            ack_ts2 = out2.ack_ts_us.max(ack_ts2);
            fill_ts2 = out2.fill_ts_us.max(fill_ts2);
            if out2.filled_qty > 1e-12 {
                total_filled2 += out2.filled_qty;
                px2_ntl += out2.filled_qty * out2.avg_px.unwrap_or(px2_live);
            } else {
                warn!(
                    "[CARRY-CLOSE-LEG2-RETRY] {} leg2 {} attempt {}/3 rem={:.6} unfilled (err={:?})",
                    pos.symbol,
                    v2,
                    attempt + 1,
                    rem2,
                    out2.err
                );
            }
        }

        // Collect any race fills that sneaked in during our parallel async cancel on Leg 1
        // and immediately close any matching delta on Leg 2 so zero unhedged leg is left behind!
        if let Some(lh) = late_fill_handle.take() {
            if let Ok((extra_q, extra_ntl)) = lh.await {
                if extra_q > 1e-12 {
                    info!(
                        "[CARRY-MAKER-LATE-FILL] {} close leg1 {} +{:.6} filled during async cancel — catching up leg2 close",
                        pos.symbol, v1, extra_q
                    );
                    let prev_ntl = filled1 * px1;
                    filled1 += extra_q;
                    px1 = (prev_ntl + extra_ntl) / filled1;
                    let extra_rem2 = spec2.floor_qty((spec2.floor_qty(filled1) - total_filled2).max(0.0));
                    if extra_rem2 >= spec2.min_base {
                        if is_lighter_venue(v2) {
                            adp2.sync_nonce_before_hedge().await;
                        }
                        let px2_extra = self
                            .books
                            .read()
                            .get(&(v2, pos.symbol.clone()))
                            .and_then(|b| b.bbo())
                            .map(|b| match side2 {
                                Side::Buy => b.ask_px,
                                Side::Sell => b.bid_px,
                            })
                            .filter(|&p| p > 0.0)
                            .unwrap_or(last_px2_live);
                        last_px2_live = px2_extra;
                        let lim2_extra = match side2 {
                            Side::Buy => spec2.round_price(px2_extra * (1.0 + slip * 2.5), true),
                            Side::Sell => spec2.round_price(px2_extra * (1.0 - slip * 2.5), false),
                        };
                        let out2_extra = adp2
                            .send_taker_ioc(TakerOrderReq {
                                symbol: pos.symbol.clone(),
                                side: side2,
                                qty: extra_rem2,
                                limit_px: lim2_extra,
                                reduce_only: true,
                                client_order_id: self.next_cloid(v2),
                                is_hedge_priority: true,
                            })
                            .await;
                        self.record_non_ws_taker_fill(
                            v2,
                            &pos.symbol,
                            side2,
                            out2_extra.filled_qty,
                        );
                        if out2_extra.filled_qty > 1e-12 {
                            total_filled2 += out2_extra.filled_qty;
                            px2_ntl += out2_extra.filled_qty * out2_extra.avg_px.unwrap_or(px2_extra);
                            ack_ts2 = out2_extra.ack_ts_us.max(ack_ts2);
                            fill_ts2 = out2_extra.fill_ts_us.max(fill_ts2);
                        } else {
                            warn!(
                                "[CARRY-CLOSE-LATE-LEG2-MISS] {} leg2 {} catch-up rem={:.6} unfilled (err={:?})",
                                pos.symbol, v2, extra_rem2, out2_extra.err
                            );
                        }
                    }
                }
            }
        }

        let px2 = if total_filled2 > 1e-12 {
            px2_ntl / total_filled2
        } else {
            last_px2_live
        };
        let (short_close_px, long_close_px) = if short_first { (px1, px2) } else { (px2, px1) };
        let usdt_fx = *self.usdt_usd_rate.lock();
        let short_close_usd = venue_price_to_usd(pos.short_venue, short_close_px, usdt_fx);
        let long_close_usd = venue_price_to_usd(pos.long_venue, long_close_px, usdt_fx);
        let exit_basis_bps = (long_close_usd / short_close_usd - 1.0) * 1e4;
        let leg1_fee_bps = if leg1_was_maker {
            spec1.maker_fee_bps
        } else {
            spec1.taker_fee_bps
        };
        let net_rt_bps = (pos.entry_basis_bps + exit_basis_bps) - pos.roundtrip_fee_bps;
        let fee1 = filled1 * venue_price_to_usd(v1, px1, usdt_fx) * (leg1_fee_bps / 1e4);
        let fee2 =
            total_filled2 * venue_price_to_usd(v2, px2, usdt_fx) * (spec2.taker_fee_bps / 1e4);

        let mid_close_usd = 0.5 * (short_close_usd + long_close_usd);
        let min_track = spec1.min_base.max(spec2.min_base) * 1.5;
        let acct = compute_close_accounting(
            pos.short_venue,
            pos.long_venue,
            initial_pos_qty,
            qty,
            filled1,
            total_filled2,
            short_first,
            pos.est_cum_funding_usd,
            mid_close_usd,
            min_track,
        );
        let closed_matched = acct.closed_matched;
        let tolerance = qty.abs().max(1.0) * 1e-12;
        let matched_legs = acct.matched_legs;
        let closed_notional_usd = closed_matched * mid_close_usd;
        let realized_basis_net_usd = closed_notional_usd * (net_rt_bps / 1e4);
        let realized_funding_usd = acct.realized_funding_usd;
        let realized_pnl_usd = realized_basis_net_usd + realized_funding_usd;
        self.telemetry.record_trade(TradeLogRecord {
            ts_us: now_us(),
            symbol: pos.symbol.clone(),
            maker_venue: pos.short_venue,
            hedge_venue: pos.long_venue,
            maker_side: Side::Buy,
            hedge_side: Side::Sell,
            qty: closed_matched,
            maker_px: short_close_px,
            hedge_px: Some(long_close_px),
            maker_fee_usd: if short_first { fee1 } else { fee2 },
            hedge_fee_usd: if short_first { fee2 } else { fee1 },
            gross_edge_bps: Some(pos.entry_basis_bps + exit_basis_bps),
            net_edge_bps: Some(net_rt_bps),
            fill_recv_to_hedge_send_ms: ((send_ts2 - fill_ts1).max(0) as f64) / 1000.0,
            fill_to_hedge_ack_ms: ((ack_ts2 - fill_ts1).max(0) as f64) / 1000.0,
            fill_to_hedge_done_ms: ((fill_ts2 - fill_ts1).max(0) as f64) / 1000.0,
            hedge_ok: matched_legs,
            hedge_err: Some(format!(
                "CARRY_CLOSE({}:{})",
                reason,
                if leg1_was_maker { "maker" } else { "taker" }
            )),
            realized_pnl_usd: Some(realized_pnl_usd),
            realized_funding_usd: Some(realized_funding_usd),
            realized_basis_net_usd: Some(realized_basis_net_usd),
        });

        // Parallel read-only cashflow ledger & legacy diff recording (§02 & §08)
        if let Some(obs) = &self.basis_observer {
            let close_ts = now_us();
            let pid = if pos.position_id.is_empty() {
                deterministic_legacy_position_id(
                    &pos.symbol,
                    pos.short_venue,
                    pos.long_venue,
                    pos.opened_ts_us,
                )
            } else {
                pos.position_id.clone()
            };
            let s_fx = if pos.short_venue == VenueId::PopDex { usdt_fx } else { 1.0 };
            let l_fx = if pos.long_venue == VenueId::PopDex { usdt_fx } else { 1.0 };
            let (s_qty_fill, l_qty_fill, s_fee_usd, l_fee_usd, s_is_m, l_is_m) = if short_first {
                (filled1, total_filled2, fee1, fee2, leg1_was_maker, false)
            } else {
                (total_filled2, filled1, fee2, fee1, false, leg1_was_maker)
            };
            let sf_in = LedgerFillInput {
                position_id: pid.clone(),
                account_alias: pos.short_venue.account_alias().to_string(),
                venue: pos.short_venue,
                market: pos.symbol.clone(),
                symbol: pos.symbol.clone(),
                trade_id: format!("close-s-{close_ts}"),
                order_id: format!("close-s-{close_ts}"),
                client_order_id: String::new(),
                side: Side::Buy,
                qty_input: FillQtyInput::Delta { qty_delta: s_qty_fill },
                price_quote: short_close_px,
                fee_quote: s_fee_usd / s_fx.max(1e-9),
                fee_source: FeeSource::Estimated,
                is_maker: s_is_m,
                fx_to_usd: s_fx,
                fx_reliable: true,
                exchange_ts_us: close_ts,
                recv_ts_us: close_ts,
            };
            let lf_in = LedgerFillInput {
                position_id: pid.clone(),
                account_alias: pos.long_venue.account_alias().to_string(),
                venue: pos.long_venue,
                market: pos.symbol.clone(),
                symbol: pos.symbol.clone(),
                trade_id: format!("close-l-{close_ts}"),
                order_id: format!("close-l-{close_ts}"),
                client_order_id: String::new(),
                side: Side::Sell,
                qty_input: FillQtyInput::Delta { qty_delta: l_qty_fill },
                price_quote: long_close_px,
                fee_quote: l_fee_usd / l_fx.max(1e-9),
                fee_source: FeeSource::Estimated,
                is_maker: l_is_m,
                fx_to_usd: l_fx,
                fx_reliable: true,
                exchange_ts_us: close_ts,
                recv_ts_us: close_ts,
            };
            let latest_close_rec = {
                let mut led = obs.ledger.lock();
                if led.summary(&pid).is_none() {
                    let known = pos.short_entry_px > 0.0 && pos.long_entry_px > 0.0 && pos.qty > 1e-12;
                    led.register_position(
                        &pid,
                        &pos.symbol,
                        LegContractSpec::linear_1x(pos.short_venue, &pos.symbol),
                        LegContractSpec::linear_1x(pos.long_venue, &pos.symbol),
                        !known,
                    );
                }
                if s_qty_fill > 1e-12 {
                    led.ingest_fill(sf_in.clone());
                }
                if l_qty_fill > 1e-12 {
                    led.ingest_fill(lf_in.clone());
                }
                led.realized_closes(&pid).last().cloned()
            };
            if s_qty_fill > 1e-12 {
                obs.record_ledger_fill_event(pos.version.max(1), pos.short_venue, pos.long_venue, &sf_in);
            }
            if l_qty_fill > 1e-12 {
                obs.record_ledger_fill_event(pos.version.max(1), pos.short_venue, pos.long_venue, &lf_in);
            }
            if let Some(rec) = latest_close_rec {
                let diff = compare_with_legacy_close(&rec, realized_basis_net_usd, realized_funding_usd);
                obs.record_legacy_close_diff(pos.version.max(1), pos.short_venue, pos.long_venue, diff);
            }
            let mode = if leg1_was_maker {
                ExecMode::MakerHedge
            } else {
                ExecMode::DualTaker
            };
            let hedge_ms = ((fill_ts2 - fill_ts1).max(0) as f64) / 1000.0;
            obs.exec_stats.lock().record_attempt(
                &pos.symbol,
                pos.short_venue,
                pos.long_venue,
                mode,
                matched_legs,
                None,
                Some(hedge_ms),
                None,
            );
        }

        // Update remaining position inventory & proportional accrued funding (or remove if fully closed).
        let pos_rem_qty = acct.pos_rem_qty;
        let order_unmatched_qty = acct.order_unmatched_qty;
        let removed_from_state = {
            let mut st = self.state.lock();
            apply_close_accounting_to_state(
                &mut st.active_positions,
                pos,
                initial_pos_qty,
                &acct,
                now_us(),
            )
        };
        if removed_from_state {
            if let Some(obs) = &self.basis_observer {
                obs.wait_tracker.lock().clear_position(&pos.position_id);
            }
        }
        let outcome = acct.outcome;
        if !matched_legs || (requested_qty.is_none() && order_unmatched_qty > tolerance) {
            warn!(
                "[CARRY-CLOSE-PARTIAL] {} reason={} requested={} leg1={} leg2={} order_unmatched={} pos_rem={}",
                pos.symbol, reason, qty, filled1, total_filled2, order_unmatched_qty, pos_rem_qty
            );
            self.telemetry.notify_telegram_key(
                "arb.carry_close",
                format!(
                    "⚠️ [套利部分平仓] {} ({})\n目标 {} · {} 成交 {} · {} 成交 {} · 双腿成交差 {}",
                    pos.symbol, reason, qty, v1, filled1, v2, total_filled2, (filled1 - total_filled2).abs()
                ),
            );
            return (outcome, removed_from_state);
        }
        if !removed_from_state {
            info!(
                "[CARRY-PARTIAL-CLOSE-OK] {} mode={} reason={} filled={:.6}/{:.6} (pos_rem={:.6}, ${:.0}) | rt_basis_net={:+.2}bp | realized_funding=${:+.3} | realized_pnl=${:+.3}",
                pos.symbol,
                if leg1_was_maker { "MAKER+HEDGE" } else { "TAKER" },
                reason,
                closed_matched,
                qty,
                pos_rem_qty,
                acct.rem_notional_usd,
                net_rt_bps,
                realized_funding_usd,
                realized_pnl_usd
            );
            let pnl_icon = if realized_pnl_usd >= 0.0 { "✅" } else { "🔻" };
            self.telemetry.notify_telegram_key(
                "arb.carry_close",
                format!(
                    "{} [套利分批止盈] {} 平仓 ${:.0}/腿 ({})\n原因: {} | 剩余 ${:.0}/腿 | 本批净盈亏 ${:+.2}\n明细: 资费 ${:+.2} · 基差&费 ${:+.2} ({:+.1}bp)",
                    pnl_icon,
                    pos.symbol,
                    closed_notional_usd,
                    if leg1_was_maker { "Maker+Hedge" } else { "Taker" },
                    reason,
                    acct.rem_notional_usd,
                    realized_pnl_usd,
                    realized_funding_usd,
                    realized_basis_net_usd,
                    net_rt_bps
                ),
            );
            return (outcome, false);
        }
        info!(
            "[CARRY-CLOSE-OK] {} mode={} reason={} qty={:.6}/{:.6} (rem={:.6}) | rt_basis_net={:+.2}bp | est_funding=${:+.3}",
            pos.symbol,
            if leg1_was_maker { "MAKER+HEDGE" } else { "TAKER" },
            reason,
            filled1,
            total_filled2,
            pos_rem_qty,
            net_rt_bps,
            realized_funding_usd
        );
        let pnl_icon = if realized_pnl_usd >= 0.0 { "✅" } else { "🔻" };
        self.telemetry.notify_telegram_key(
            "arb.carry_close",
            format!(
                "{} [套利平仓] {} ${:.0}/腿 ({})\n原因: {} | 净盈亏 ${:+.2}\n明细: 资费 ${:+.2} · 基差&费 ${:+.2} ({:+.1}bp)",
                pnl_icon,
                pos.symbol,
                closed_notional_usd,
                if leg1_was_maker { "Maker+Hedge" } else { "Taker" },
                reason,
                realized_pnl_usd,
                realized_funding_usd,
                realized_basis_net_usd,
                net_rt_bps
            ),
        );
        (outcome, removed_from_state)
    }

    fn refresh_kpis_and_persist(
        &self,
        quotes: &[CarryCandidateQuote],
        now: i64,
        usdt_usd_rate: f64,
    ) {
        let pool_snaps = self.risk.lock().pool_margin_snapshots();
        let rebalance_plan = compute_pool_rebalance_plan(&pool_snaps);
        let (cr_cnt, eq_cnt, tot_ntl, w_live, w_hist, est_daily, top_log) = {
            let mut st = self.state.lock();
            st.updated_ts_us = now;
            st.enabled = self.cfg.enabled;
            st.rebalance_interval_sec = self.cfg.rebalance_interval_sec;
            st.max_active_positions = self.cfg.max_active_positions;
            st.max_equity_positions = self.cfg.max_equity_positions;
            st.position_notional_usd = self.cfg.position_notional_usd;
            st.usdt_usd_rate = usdt_usd_rate;

            let (cr_cnt, eq_cnt) = self.slot_counts(&st.active_positions);
            let tot_ntl: f64 = st.active_positions.iter().map(|p| p.notional_usd).sum();
            let (w_live, w_hist) = if tot_ntl > 1e-6 {
                let wl = st
                    .active_positions
                    .iter()
                    .map(|p| p.notional_usd * p.last_live_apr_pct)
                    .sum::<f64>()
                    / tot_ntl;
                let wh = st
                    .active_positions
                    .iter()
                    .map(|p| {
                        p.notional_usd * (0.65 * p.last_hist24_apr_pct + 0.35 * p.last_hist72_apr_pct)
                    })
                    .sum::<f64>()
                    / tot_ntl;
                (wl, wh)
            } else {
                (0.0, 0.0)
            };
            let est_daily = tot_ntl * (w_live / 100.0) / 365.0;
            let accrued: f64 = st.active_positions.iter().map(|p| p.est_cum_funding_usd).sum();

            st.pool_balances = pool_snaps
                .iter()
                .map(|&(v, eq, free, ratio)| PoolMarginSummary {
                    venue: v,
                    equity_usd: eq,
                    free_margin_usd: free,
                    free_margin_ratio: ratio,
                })
                .collect();
            st.rebalance_plan = rebalance_plan.clone();
            st.portfolio_notional_usd = tot_ntl;
            st.weighted_live_apr_pct = w_live;
            st.weighted_hist_apr_pct = w_hist;
            st.est_daily_usd = est_daily;
            st.total_est_accrued_usd = accrued;
            st.top_candidates = quotes.iter().take(24).cloned().collect();
            for adv in &rebalance_plan {
                info!("[CARRY-REBAL] {}", adv.summary);
            }

            let top_str: Vec<String> = quotes
                .iter()
                .take(4)
                .map(|q| {
                    format!(
                        "{}({}->{} {:+.0}%/{:+.0}% ok={})",
                        q.symbol,
                        q.short_venue.as_str(),
                        q.long_venue.as_str(),
                        q.live_apr_pct,
                        q.hist_apr_pct,
                        q.eligible
                    )
                })
                .collect();
            (
                cr_cnt,
                eq_cnt,
                tot_ntl,
                w_live,
                w_hist,
                est_daily,
                top_str.join(", "),
            )
        };

        self.persist_state();
        let slot_desc = if self.cfg.max_equity_positions > 0 {
            format!(
                "cr={}/{} eq={}/{}",
                cr_cnt, self.cfg.max_active_positions, eq_cnt, self.cfg.max_equity_positions
            )
        } else {
            format!("{}/{}", cr_cnt + eq_cnt, self.cfg.max_active_positions)
        };
        info!(
            "[CARRY-SCAN] active={} notional=${:.0}/leg w_apr={:+.1}% (hist={:+.1}%) est_day=${:+.2} usdt_fx={:+.1}bp | top=[{}]",
            slot_desc,
            tot_ntl,
            w_live,
            w_hist,
            est_daily,
            (usdt_usd_rate - 1.0) * 1e4,
            top_log
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg() -> CarryStrategyConfig {
        CarryStrategyConfig {
            enabled: true,
            min_entry_apr_pct: 20.0,
            min_hist_apr_pct: 15.0,
            exit_apr_pct: 6.0,
            flip_exit_apr_pct: -10.0,
            min_hold_hours: 8.0,
            max_entry_adverse_basis_bps: 15.0,
            max_payback_hours: 48.0,
            min_24h_vol_usd: 50_000.0,
            max_leg_spread_bps: 15.0,
            position_notional_usd: 180.0,
            take_profit_basis_bps: 15.0,
            ..Default::default()
        }
    }

    #[test]
    fn test_carry_scoring_filters_spikes_and_rewards_zero_fee_lighter() {
        let cfg = test_cfg();

        // 1. Persistent XMR spread: HL (+10.9%) vs LRH (-200% live, -160% hist) => eligible & tiny payback!
        let hl = VenueFundingData {
            live_apr_pct: 10.9,
            avg24_apr_pct: -20.0,
            avg72_apr_pct: 0.0,
            vol_24h_usd: Some(20_000_000.0),
            has_hist: true,
        };
        let lrh = VenueFundingData {
            live_apr_pct: -200.0,
            avg24_apr_pct: -180.0,
            avg72_apr_pct: -120.0,
            vol_24h_usd: None,
            has_hist: true,
        };
        let q = score_carry_pair(
            &cfg,
            "XMR",
            VenueId::HlMain,
            VenueId::LighterRh,
            &hl,
            &lrh,
            334.30,
            334.40,
            4.0,
            4.2,
            2000.0,
            1500.0,
            4.5,
            0.0,
        );
        assert!(q.eligible, "expected XMR eligible, got {}", q.reason);
        assert!((q.roundtrip_fee_bps - 9.0).abs() < 1e-6);
        assert!(q.payback_hours < 8.0);
        assert!(q.score_apr_pct > 150.0);

        // 2. Fleeting 1h spike (live +40% but 24h/72h avg +2%) MUST be rejected by hist_apr filter!
        let spike_s = VenueFundingData {
            live_apr_pct: 45.0,
            avg24_apr_pct: 5.0,
            avg72_apr_pct: 5.0,
            vol_24h_usd: Some(1_000_000.0),
            has_hist: true,
        };
        let spike_l = VenueFundingData {
            live_apr_pct: 5.0,
            avg24_apr_pct: 3.0,
            avg72_apr_pct: 3.0,
            vol_24h_usd: Some(1_000_000.0),
            has_hist: true,
        };
        let q_spike = score_carry_pair(
            &cfg,
            "SPIKE",
            VenueId::Arcus,
            VenueId::HlMain,
            &spike_s,
            &spike_l,
            100.0,
            100.0,
            2.0,
            2.0,
            5000.0,
            5000.0,
            4.5,
            4.5,
        );
        assert!(!q_spike.eligible);
        assert!(q_spike.reason.contains("hist_apr"));

        // 3. Dual-high-fee Taker gate (> 10bp RT, e.g. PopDEX 3.2bp + Arcus 4.5bp = 15.4bp RT):
        //    REJECT unless entry_basis >= +8bp OR hist24 >= 80%.
        let med_s = VenueFundingData {
            live_apr_pct: 64.0,
            avg24_apr_pct: 58.0,
            avg72_apr_pct: 50.0,
            vol_24h_usd: Some(5_000_000.0),
            has_hist: true,
        };
        let med_l = VenueFundingData {
            live_apr_pct: 10.0,
            avg24_apr_pct: 10.0,
            avg72_apr_pct: 10.0,
            vol_24h_usd: Some(5_000_000.0),
            has_hist: true,
        };
        // 3a. LIT-like PopDEX<->Arcus (15.4bp RT, +3.7bp basis, +48% hist24) => BLOCKED by high_fee!
        let q_hf_block = score_carry_pair(
            &cfg,
            "LIT",
            VenueId::PopDex,
            VenueId::Arcus,
            &med_s,
            &med_l,
            100.037,
            100.0,
            3.0,
            3.0,
            5000.0,
            5000.0,
            3.2,
            4.5,
        );
        assert!(!q_hf_block.eligible);
        assert!(
            q_hf_block.reason.contains("high_fee"),
            "expected high_fee rejection, got {}",
            q_hf_block.reason
        );

        // 3b. Same 15.4bp RT pair WITH positive entry basis (+9bp >= +8bp) => ALLOWED!
        let q_hf_basis_ok = score_carry_pair(
            &cfg,
            "LIT",
            VenueId::PopDex,
            VenueId::Arcus,
            &med_s,
            &med_l,
            100.09,
            100.0,
            3.0,
            3.0,
            5000.0,
            5000.0,
            3.2,
            4.5,
        );
        assert!(
            q_hf_basis_ok.eligible,
            "expected +9bp basis high-fee pair eligible, got {}",
            q_hf_basis_ok.reason
        );

        // 3c. Same 15.4bp RT pair WITH durable hist24 (+85% >= 80%) => ALLOWED!
        let strong_s = VenueFundingData {
            live_apr_pct: 95.0,
            avg24_apr_pct: 95.0,
            avg72_apr_pct: 80.0,
            vol_24h_usd: Some(5_000_000.0),
            has_hist: true,
        };
        let q_hf_apr_ok = score_carry_pair(
            &cfg,
            "STRK",
            VenueId::PopDex,
            VenueId::Arcus,
            &strong_s,
            &med_l,
            100.01,
            100.0,
            3.0,
            3.0,
            5000.0,
            5000.0,
            3.2,
            4.5,
        );
        assert!(
            q_hf_apr_ok.eligible,
            "expected +85% hist24 high-fee pair eligible, got {}",
            q_hf_apr_ok.reason
        );

        // 3d. Low-fee PopDEX<->Lighter (6.4bp RT <= 10bp) with modest basis/hist24 => ALLOWED!
        let q_low_fee = score_carry_pair(
            &cfg,
            "TRUMP",
            VenueId::PopDex,
            VenueId::LighterMain,
            &med_s,
            &med_l,
            100.01,
            100.0,
            3.0,
            3.0,
            5000.0,
            5000.0,
            3.2,
            0.0,
        );
        assert!(
            q_low_fee.eligible,
            "expected 6.4bp PopDEX<->Lighter eligible, got {}",
            q_low_fee.reason
        );
    }

    #[test]
    fn test_carry_exit_rules_hold_flip_decay_and_take_profit() {
        let cfg = test_cfg();
        let opened = 1_000_000_000_000i64;
        let pos = CarryPosition {
            symbol: "AAVE".into(),
            short_venue: VenueId::Arcus,
            long_venue: VenueId::LighterRh,
            qty: 2.0,
            notional_usd: 180.0,
            short_entry_px: 90.05,
            long_entry_px: 90.00,
            entry_basis_bps: 5.5,
            roundtrip_fee_bps: 9.0,
            opened_ts_us: opened,
            last_update_ts_us: opened,
            last_live_apr_pct: 55.0,
            last_hist24_apr_pct: 40.0,
            last_hist72_apr_pct: 25.0,
            last_exit_basis_bps: -5.5,
            est_cum_funding_usd: 0.0,
            short_move_pct: 0.0,
            min_liq_dist_pct: None,
            min_venue_free_ratio: None,
            stale_live_streak: 0,
            severe_flip_streak: 0,
            last_trade_ts_us: 0,
            position_id: String::new(),
            version: 1,
        };

        // 1. After 2 hours (< min_hold 8h) soft decay to +4% should HOLD (don't churn fees!)
        let t_2h = opened + 2 * 3_600_000_000;
        assert_eq!(
            evaluate_carry_exit(&cfg, &pos, t_2h, 4.0, 4.0, -5.0, None, false),
            ExitDecision::Hold
        );

        // 2. Hard funding flip (-15% live & -5% 24h) exits IMMEDIATELY even at 2h!
        assert_eq!(
            evaluate_carry_exit(&cfg, &pos, t_2h, -15.0, -5.0, -5.0, None, false),
            ExitDecision::Exit("funding_flip")
        );

        // 3. Basis take-profit (+20bp exit => net 5.5 + 20 - 9 = +16.5bp >= 15bp) while live < 12%
        assert_eq!(
            evaluate_carry_exit(&cfg, &pos, t_2h, 8.0, 15.0, 20.0, None, false),
            ExitDecision::Exit("basis_take_profit")
        );
        // ...and holds when net basis is below 15bp (+17bp exit => net 5.5 + 17 - 9 = +13.5bp < 15bp)
        assert_eq!(
            evaluate_carry_exit(&cfg, &pos, t_2h, 8.0, 15.0, 17.0, None, false),
            ExitDecision::Hold
        );

        // 4. After 9 hours (>= min_hold 8h) soft decay below 6%:
        //    - HOLD if net exit is still a loss (< -2bp) OR exit basis is wider than -4bp while funding >= -5%
        //    - EXIT cleanly once accrued funding brings total net >= -2bp AND exit basis tightens >= -4bp!
        let t_9h = opened + 9 * 3_600_000_000;
        assert_eq!(
            evaluate_carry_exit(&cfg, &pos, t_9h, 4.0, 4.5, -5.0, None, false),
            ExitDecision::Hold
        );
        let mut funded_pos = pos.clone();
        funded_pos.est_cum_funding_usd = 0.16; // +8.9bp funding
        // Even with positive funding, -5.0bp exit basis (< -4.0bp) patiently holds for tighter basis!
        assert_eq!(
            evaluate_carry_exit(&cfg, &funded_pos, t_9h, 4.0, 4.5, -5.0, None, false),
            ExitDecision::Hold
        );
        // Once basis narrows to -3.5bp (>= -4.0bp; total net = 5.5 - 3.5 - 9.0 + 8.9 = +1.9bp >= -2bp), exits cleanly!
        assert_eq!(
            evaluate_carry_exit(&cfg, &funded_pos, t_9h, 4.0, 4.5, -3.5, None, false),
            ExitDecision::Exit("apr_decay")
        );

        // 4b. Stale zero-APR escape: MUST NOT whipsaw on single-scan dips, <24h hold, hist24 >= 12%,
        //     hostile exit basis (< -4bp), or net loss (< -2bp) while funding >= -5%.
        let t_14h = opened + 14 * 3_600_000_000;
        let t_25h = opened + 25 * 3_600_000_000;
        let mut stale_pos = pos.clone();
        stale_pos.stale_live_streak = 6;
        stale_pos.est_cum_funding_usd = 0.12; // +6.7bp funding => 5.5 - 3.5 - 9.0 + 6.7 = -0.3bp >= -2bp
        // Too early (< 24h) => HOLD even with streak=6 and cooled hist24
        assert_eq!(
            evaluate_carry_exit(&cfg, &stale_pos, t_14h, 0.0, 10.0, 0.2, None, true),
            ExitDecision::Hold
        );
        // Hist24 still >= 12% (e.g. ONDO +19.4% / INJ +67.4%) => HOLD even after 25h & streak=6
        assert_eq!(
            evaluate_carry_exit(&cfg, &stale_pos, t_25h, 0.0, 18.0, 0.2, None, true),
            ExitDecision::Hold
        );
        // Transient dip (streak < 6) => HOLD even after 25h & cooled hist24
        let mut transient_pos = stale_pos.clone();
        transient_pos.stale_live_streak = 5;
        assert_eq!(
            evaluate_carry_exit(&cfg, &transient_pos, t_25h, 0.0, 10.0, 0.2, None, true),
            ExitDecision::Hold
        );
        // Sustained collapse (>= 24h, streak >= 6, hist24 < 12%, clean exit basis >= -4bp, net >= -2bp) => EXIT
        assert_eq!(
            evaluate_carry_exit(&cfg, &stale_pos, t_25h, 0.0, 10.0, -3.5, None, true),
            ExitDecision::Exit("apr_decay_live")
        );
        // ...but holds when exit basis is hostile (< -4bp, e.g. -6bp) and net RT basis < -2bp
        let mut bad_entry_pos = stale_pos.clone();
        bad_entry_pos.entry_basis_bps = -14.4; // like INJ
        assert_eq!(
            evaluate_carry_exit(&cfg, &bad_entry_pos, t_25h, 0.0, 10.0, -6.0, None, true),
            ExitDecision::Hold
        );
        // ...while still allowing exit if strong positive entry basis kept net RT basis >= -2bp
        let mut windfall_entry_pos = stale_pos.clone();
        windfall_entry_pos.entry_basis_bps = 13.0; // 13 - 5 - 9 = -1.0bp >= -2.0bp
        assert_eq!(
            evaluate_carry_exit(&cfg, &windfall_entry_pos, t_25h, 0.0, 10.0, -5.0, None, true),
            ExitDecision::Exit("apr_decay_live")
        );
        // 4c. Anti-loss guard (WLFI / ICP / PONS regression): refuse to realize a net loss (< -2bp)
        //     on `apr_decay` or `apr_decay_live` while funding is non-inverted (>= -5%) and held < 72h;
        //     allow exit once funding turns sharply negative (< -5%) or >= 72h stale cap.
        let mut wlfi_loss_pos = stale_pos.clone();
        wlfi_loss_pos.entry_basis_bps = -22.0; // -22 - 2 - 9 = -33bp net basis, +10bp funding => -23bp total
        wlfi_loss_pos.est_cum_funding_usd = 0.18;
        assert_eq!(
            evaluate_carry_exit(&cfg, &wlfi_loss_pos, t_25h, 1.0, 8.0, -2.0, None, true),
            ExitDecision::Hold
        );
        assert_eq!(
            evaluate_carry_exit(&cfg, &wlfi_loss_pos, t_25h, -6.0, 8.0, -2.0, None, true),
            ExitDecision::Exit("apr_decay_live")
        );
        let t_73h = opened + 73 * 3_600_000_000;
        assert_eq!(
            evaluate_carry_exit(&cfg, &wlfi_loss_pos, t_73h, 1.0, 8.0, -2.0, None, true),
            ExitDecision::Exit("apr_decay_live")
        );
        // 4d. PONS (-0.4% live, $0 funding, -28bp net) and ICP (+1.3% live, -12bp net) MUST HOLD on `apr_decay`!
        let mut pons_pos = pos.clone();
        pons_pos.entry_basis_bps = 5.65;
        pons_pos.roundtrip_fee_bps = 7.6;
        pons_pos.est_cum_funding_usd = 0.0;
        assert_eq!(
            evaluate_carry_exit(&cfg, &pons_pos, t_9h, -0.4, 2.4, -26.0, None, false),
            ExitDecision::Hold
        );
        let mut icp_pos = pos.clone();
        icp_pos.entry_basis_bps = -1.96;
        icp_pos.roundtrip_fee_bps = 3.0;
        icp_pos.est_cum_funding_usd = 0.077; // +3.5bp funding, -11bp exit => -12.5bp net
        assert_eq!(
            evaluate_carry_exit(&cfg, &icp_pos, t_25h, 1.3, 5.0, -11.0, None, false),
            ExitDecision::Hold
        );
        // Once ICP basis improves to +0.5bp (net = -1.96 + 0.5 - 3.0 + 3.5 = -0.96bp >= -2bp), exits cleanly!
        assert_eq!(
            evaluate_carry_exit(&cfg, &icp_pos, t_25h, 1.3, 5.0, 0.5, None, false),
            ExitDecision::Exit("apr_decay")
        );
        // Non-liquidation exits (including funding_flip!) NEVER allow dual-Taker fallback;
        // ONLY true liquidation-safety emergencies do!
        assert!(!allow_taker_fallback_on_close("apr_decay", true));
        assert!(!allow_taker_fallback_on_close("apr_decay_live", true));
        assert!(!allow_taker_fallback_on_close("smart_rotation", true));
        assert!(!allow_taker_fallback_on_close("basis_take_profit", true));
        assert!(!allow_taker_fallback_on_close("funding_flip", true));
        assert!(!allow_taker_fallback_on_close("funding_flip_severe", true));
        assert!(allow_taker_fallback_on_close("liq_distance_guard", true));
        assert!(allow_taker_fallback_on_close("low_venue_margin_guard", true));

        let good_alt = CarryCandidateQuote {
            symbol: "INJ".into(),
            asset_class: AssetClass::Crypto,
            short_venue: VenueId::Arcus,
            long_venue: VenueId::LighterRh,
            maker_leg: None,
            target_notional_usd: 180.0,
            live_apr_pct: 95.0,
            hist24_apr_pct: 55.0,
            hist72_apr_pct: 40.0,
            hist_apr_pct: 50.0,
            composite_apr_pct: 72.5,
            score_apr_pct: 80.0,
            entry_basis_bps: 2.0,
            max_adverse_basis_bps: 0.0,
            roundtrip_fee_bps: 9.0,
            payback_hours: 10.0,
            short_spread_bps: 3.0,
            long_spread_bps: 3.0,
            short_bid_depth_usd: 2000.0,
            long_ask_depth_usd: 2000.0,
            min_vol_usd: Some(500_000.0),
            eligible: true,
            reason: "ok".into(),
        };

        // 5. Smart rotation: ONLY when decayed (< 10% APR), clean exit basis (>= -4bp), AND
        //    strictly net-profitable on exit (accrued funding + net basis > 0bp).
        let t_20h = opened + 20 * 3_600_000_000;
        let mut profitable_pos = pos.clone();
        profitable_pos.est_cum_funding_usd = 0.20; // +11.1bp on $180; net_basis(5.5 - 2.0 - 9.0 = -5.5bp) => total +5.6bp > 0
        assert_eq!(
            evaluate_carry_exit(&cfg, &profitable_pos, t_20h, 8.0, 9.0, -2.0, Some(&good_alt), true),
            ExitDecision::Exit("smart_rotation")
        );

        // 5a. BLOCK smart rotation when closing would realize a NET LOSS (like WLD: +$0.066 funding < fees/basis!)
        let mut losing_pos = pos.clone();
        losing_pos.est_cum_funding_usd = 0.066; // +3.67bp on $180; net_basis = -5.5bp => total -1.83bp <= 0
        assert_eq!(
            evaluate_carry_exit(&cfg, &losing_pos, t_20h, 8.0, 9.0, -2.0, Some(&good_alt), true),
            ExitDecision::Hold
        );

        // 5b. BLOCK smart rotation when current position is still earning >= 10% APR (e.g. WLD +23%)
        assert_eq!(
            evaluate_carry_exit(&cfg, &profitable_pos, t_20h, 23.0, 12.0, -2.0, Some(&good_alt), true),
            ExitDecision::Hold
        );

        // 5c. BLOCK smart rotation when exit basis is hostile (< -4bp, e.g. -6bp) even if net profitable
        let mut rich_pos = pos.clone();
        rich_pos.est_cum_funding_usd = 0.50; // +27.8bp
        assert_eq!(
            evaluate_carry_exit(&cfg, &rich_pos, t_20h, 8.0, 8.0, -6.0, Some(&good_alt), true),
            ExitDecision::Hold
        );

        // 5d. BLOCK smart rotation when replacement has weak historical APR (< 25%) or slow switching payback (> 48h)
        let weak_hist_alt = CarryCandidateQuote {
            hist_apr_pct: 18.0,
            ..good_alt.clone()
        };
        assert_eq!(
            evaluate_carry_exit(&cfg, &profitable_pos, t_20h, 8.0, 8.0, -2.0, Some(&weak_hist_alt), true),
            ExitDecision::Hold
        );
        let costly_alt = CarryCandidateQuote {
            score_apr_pct: 45.0, // gain = 37% (~0.42bp/h)
            entry_basis_bps: -14.0,
            roundtrip_fee_bps: 18.0, // switch_cost = (4.5+2)+(18+14) = 38.5bp => ~91h payback > 48h!
            ..good_alt.clone()
        };
        assert_eq!(
            evaluate_carry_exit(&cfg, &profitable_pos, t_20h, 8.0, 8.0, -2.0, Some(&costly_alt), true),
            ExitDecision::Hold
        );
    }

    #[test]
    fn test_common_qty_respects_coarsest_step() {
        let mk_spec = |step: f64, dec: u32| InstrumentSpec {
            venue: VenueId::HlMain,
            symbol: "AAVE".into(),
            venue_symbol: "AAVE".into(),
            market_id: 1,
            price_decimals: 2,
            size_decimals: dec,
            tick_size: 0.01,
            step_size: step,
            min_base: step,
            min_notional: 10.0,
            maker_fee_bps: 1.5,
            taker_fee_bps: 4.5,
            max_leverage: 10.0,
            use_hl_sigfig: true,
            tick_tiers: Vec::new(),
        };
        let s1 = mk_spec(0.01, 2);
        let s2 = mk_spec(0.001, 3);
        let q = compute_common_qty(180.0, 88.0, &s1, &s2).unwrap();
        // 180 / 88 = 2.0454 -> floored to 0.01 = 2.04
        assert!((q - 2.04).abs() < 1e-9);
    }

    #[test]
    fn test_single_leg_anti_liquidation_escape_valve() {
        let cfg = test_cfg();
        let pos = CarryPosition {
            symbol: "LIT".into(),
            short_venue: VenueId::LighterRh,
            long_venue: VenueId::Arcus,
            qty: 94.1,
            notional_usd: 180.0,
            short_entry_px: 2.0,
            long_entry_px: 2.0,
            entry_basis_bps: 0.0,
            roundtrip_fee_bps: 9.0,
            opened_ts_us: 0,
            last_update_ts_us: 0,
            last_live_apr_pct: 35.0,
            last_hist24_apr_pct: 30.0,
            last_hist72_apr_pct: 25.0,
            last_exit_basis_bps: 0.0,
            est_cum_funding_usd: 0.0,
            short_move_pct: 0.0,
            min_liq_dist_pct: None,
            min_venue_free_ratio: None,
            stale_live_streak: 0,
            severe_flip_streak: 0,
            last_trade_ts_us: 0,
            position_id: String::new(),
            version: 1,
        };

        // 1. Healthy normal move (+10%, liq at $5.6 -> +154% dist, free margin 56% / 86%) => HOLD
        let (d0, s0) = evaluate_single_leg_safety(
            &cfg,
            &pos,
            Some(2.20),
            Some(2.20),
            Some(5.60),
            None,
            Some(0.56),
            Some(0.86),
        );
        assert_eq!(d0, ExitDecision::Hold);
        assert!(s0.min_liq_dist_pct.unwrap() > 150.0);

        // 2. Short squeeze (+48% >= +45% guard) => immediate dual-leg exit!
        let (d1, _) = evaluate_single_leg_safety(
            &cfg,
            &pos,
            Some(2.96),
            Some(2.96),
            Some(5.60),
            None,
            Some(0.35),
            Some(0.90),
        );
        assert_eq!(d1, ExitDecision::Exit("short_squeeze_guard"));

        // 3. On-chain liquidation distance drops to 38% (< 45% guard) => immediate exit!
        let (d2, _) = evaluate_single_leg_safety(
            &cfg,
            &pos,
            Some(2.50),
            Some(2.50),
            Some(3.45),
            None,
            Some(0.35),
            Some(0.85),
        );
        assert_eq!(d2, ExitDecision::Exit("liq_distance_guard"));

        // 4. Venue free margin ratio falls to 19% (< 22% guard) => low_venue_margin_guard!
        let (d3, s3) = evaluate_single_leg_safety(
            &cfg,
            &pos,
            Some(2.30),
            Some(2.30),
            Some(5.60),
            None,
            Some(0.19),
            Some(0.85),
        );
        assert_eq!(d3, ExitDecision::Exit("low_venue_margin_guard"));
        assert_eq!(s3.distressed_venue, Some(VenueId::LighterRh));
    }

    #[test]
    fn test_carry_leg_order_prefers_entropy_io_and_non_lighter_first() {
        // EntropyIo (~800ms HIP-3) always runs FIRST whether short or long
        assert!(prefer_short_leg_first(VenueId::EntropyIo, VenueId::LighterRh));
        assert!(prefer_short_leg_first(VenueId::EntropyIo, VenueId::Arcus));
        assert!(!prefer_short_leg_first(VenueId::Arcus, VenueId::EntropyIo));
        assert!(!prefer_short_leg_first(VenueId::LighterRh, VenueId::EntropyIo));
        // Crypto pairs: non-Lighter executes before 0bp Lighter
        assert!(prefer_short_leg_first(VenueId::HlMain, VenueId::LighterMain));
        assert!(!prefer_short_leg_first(VenueId::LighterMain, VenueId::HlMain));
        assert!(prefer_short_leg_first(VenueId::Arcus, VenueId::LighterRh));
    }

    #[test]
    fn test_popdex_usdt_fx_normalization_blocks_discounted_shorts_and_keeps_rt_basis_exact() {
        let mut cfg = test_cfg();
        cfg.max_entry_adverse_basis_bps = 6.0;
        let sf = VenueFundingData {
            live_apr_pct: 50.0,
            avg24_apr_pct: 40.0,
            avg72_apr_pct: 40.0,
            vol_24h_usd: Some(500_000.0),
            has_hist: true,
        };
        let lf = VenueFundingData {
            live_apr_pct: 0.0,
            avg24_apr_pct: 0.0,
            avg72_apr_pct: 0.0,
            vol_24h_usd: Some(500_000.0),
            has_hist: true,
        };
        // USDT at -12bp discount (1 USDT = 0.9988 USDC).
        // Raw PopDEX bid = 0.09883 USDT, Lighter ask = 0.09882 USDC looks like +1.0bp raw,
        // but in USD PopDEX is actually -11.0bp cheap -> MUST be rejected!
        let fx = 0.9988;
        let s_usd = venue_price_to_usd(VenueId::PopDex, 0.09883, fx);
        let l_usd = venue_price_to_usd(VenueId::LighterMain, 0.09882, fx);
        let q_short_pd = score_carry_pair(
            &cfg,
            "ARB",
            VenueId::PopDex,
            VenueId::LighterMain,
            &sf,
            &lf,
            s_usd,
            l_usd,
            2.0,
            2.0,
            1000.0,
            1000.0,
            3.2,
            2.8,
        );
        assert!(!q_short_pd.eligible);
        assert!(q_short_pd.entry_basis_bps < -10.0, "got {}", q_short_pd.entry_basis_bps);
        assert!((q_short_pd.roundtrip_fee_bps - 12.0).abs() < 1e-9);

        // Opposite direction (SHORT HL USDC / LONG PopDEX USDT) at same raw prices gets +11bp USD edge!
        let s_hl_usd = venue_price_to_usd(VenueId::HlMain, 353.073, fx);
        let l_pd_usd = venue_price_to_usd(VenueId::PopDex, 353.100, fx);
        let ent_bps = (s_hl_usd / l_pd_usd - 1.0) * 1e4;
        assert!(ent_bps > 10.0, "expected > +10bp, got {}", ent_bps);

        // Verify round-trip USD basis matches exact (S0 - S1)*fx + (L1 - L0) when closing at parity:
        let s0 = 0.09883;
        let l0 = 0.09882;
        let s1 = 0.10000;
        let l1 = 0.10000 * fx; // parity at exit
        let ent = (venue_price_to_usd(VenueId::PopDex, s0, fx) / l0 - 1.0) * 1e4;
        let ex = (l1 / venue_price_to_usd(VenueId::PopDex, s1, fx) - 1.0) * 1e4;
        let exact_pnl_bps = ((s0 - s1) * fx + (l1 - l0)) / l0 * 1e4;
        assert!(((ent + ex) - exact_pnl_bps).abs() < 0.2, "rt={} vs exact={}", ent + ex, exact_pnl_bps);
    }

    #[test]
    fn test_maker_leg_selection_never_picks_lighter_and_prefers_highest_fee_savings() {
        // Lighter paired with Arcus/PopDEX/HL -> ALWAYS picks non-Lighter as Maker!
        assert_eq!(
            choose_maker_leg(VenueId::Arcus, VenueId::LighterMain, 0.0, 4.5, 0.0, 0.0, 5.0, 2.0),
            Some(true)
        );
        assert_eq!(
            choose_maker_leg(VenueId::LighterMain, VenueId::PopDex, 0.0, 0.0, 1.0, 3.2, 2.0, 5.0),
            Some(false)
        );
        assert_eq!(
            choose_maker_leg(VenueId::LighterRh, VenueId::HlMain, 0.0, 0.0, 1.5, 4.5, 2.0, 2.0),
            Some(false)
        );
        // Arcus (4.5bp savings) vs PopDEX (2.2bp savings) -> picks Arcus!
        assert_eq!(
            choose_maker_leg(VenueId::PopDex, VenueId::Arcus, 1.0, 3.2, 0.0, 4.5, 3.0, 3.0),
            Some(false)
        );
        // Arcus (4.5bp savings) vs EntropyIo (0.6bp savings) -> picks Arcus!
        assert_eq!(
            choose_maker_leg(VenueId::EntropyIo, VenueId::Arcus, 0.3, 0.9, 0.0, 4.5, 3.0, 3.0),
            Some(false)
        );
        // Lighter <-> Lighter -> None
        assert_eq!(
            choose_maker_leg(VenueId::LighterMain, VenueId::LighterRh, 0.0, 0.0, 0.0, 0.0, 2.0, 2.0),
            None
        );
    }

    #[test]
    fn test_maker_exec_scoring_unlocks_high_fee_and_wide_maker_spread_pairs() {
        let mut cfg = test_cfg();
        cfg.maker_exec_enabled = true;
        cfg.position_notional_usd = 300.0;
        cfg.high_apr_threshold_pct = 60.0;
        cfg.high_apr_notional_usd = 380.0;
        cfg.low_apr_threshold_pct = 30.0;
        cfg.low_apr_notional_usd = 220.0;
        cfg.max_leg_spread_bps = 15.0;

        let sf = VenueFundingData {
            live_apr_pct: 70.0,
            avg24_apr_pct: 62.0,
            avg72_apr_pct: 58.0,
            vol_24h_usd: Some(2_000_000.0),
            has_hist: true,
        };
        let lf = VenueFundingData {
            live_apr_pct: 5.0,
            avg24_apr_pct: 5.0,
            avg72_apr_pct: 5.0,
            vol_24h_usd: Some(2_000_000.0),
            has_hist: true,
        };

        // PopDEX (1.0/3.2bp) short vs Arcus (0.0/4.5bp) long with 18bp spread on Arcus (Maker leg):
        // Under Maker exec: Arcus is Maker (0bp) -> RT fee drops 15.4bp -> 6.4bp (< 10bp)!
        // Wide 18bp spread on Arcus Maker leg is ALLOWED (<= 25bp) and gets midpoint basis!
        // Composite APR = 60.5% with hist 55.6% >= 30% -> sized at high_apr_notional_usd = $380!
        let q = score_carry_pair_with_exec(
            &cfg,
            "LIT",
            AssetClass::Crypto,
            VenueId::PopDex,
            VenueId::Arcus,
            &sf,
            &lf,
            100.00,
            100.02,
            99.91,
            100.09,
            2.0,
            18.0,
            2000.0,
            1000.0,
            1.0,
            3.2,
            0.0,
            4.5,
        );
        assert!(q.eligible, "expected eligible under maker exec, got {}", q.reason);
        assert_eq!(q.maker_leg, Some(VenueId::Arcus));
        assert!((q.roundtrip_fee_bps - 6.4).abs() < 1e-6);
        assert!((q.target_notional_usd - 380.0).abs() < 1e-6);

        // Low-APR pair (~24% composite) gets low_apr_notional_usd = $220!
        let sf_low = VenueFundingData {
            live_apr_pct: 26.0,
            avg24_apr_pct: 22.0,
            avg72_apr_pct: 22.0,
            vol_24h_usd: Some(2_000_000.0),
            has_hist: true,
        };
        let q_low = score_carry_pair_with_exec(
            &cfg,
            "DOT",
            AssetClass::Crypto,
            VenueId::HlMain,
            VenueId::LighterMain,
            &sf_low,
            &lf,
            10.00,
            10.002,
            9.999,
            10.001,
            2.0,
            2.0,
            2000.0,
            2000.0,
            1.5,
            4.5,
            0.0,
            0.0,
        );
        assert!(q_low.eligible, "got {}", q_low.reason);
        assert_eq!(q_low.maker_leg, Some(VenueId::HlMain));
        assert!((q_low.roundtrip_fee_bps - 3.0).abs() < 1e-6);
        assert!((q_low.target_notional_usd - 220.0).abs() < 1e-6);
    }

    #[test]
    fn test_merge_discovered_candidates_respects_exclusions_and_caps() {
        let existing = vec![CarryCandidateConfig {
            symbol: "FIL".into(),
            venues: vec![VenueId::HlMain, VenueId::LighterMain],
            asset_class: AssetClass::Crypto,
            lighter_symbol: None,
            lighter_main_symbol: None,
            arcus_symbol: None,
            entropy_symbol: None,
            popdex_symbol: None,
            bulk_symbol: None,
            backpack_symbol: None,
            ondo_symbol: None,
            xyz_symbol: None,
        }];
        let excluded: HashSet<String> = ["ETH", "SOL", "BTC", "SPY"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let disc_cr = vec![
            ("ETH".into(), vec![VenueId::HlMain, VenueId::LighterMain, VenueId::PopDex], 1e9),
            ("FIL".into(), vec![VenueId::HlMain, VenueId::LighterMain, VenueId::Arcus], 5e6),
            ("ZEC".into(), vec![VenueId::HlMain, VenueId::LighterMain, VenueId::Arcus], 2e6),
            ("APT".into(), vec![VenueId::HlMain, VenueId::LighterMain], 1e6),
        ];
        let disc_eq = vec![
            ("SPY".into(), vec![VenueId::Arcus, VenueId::LighterRh], 5e7),
            ("NVDA".into(), vec![VenueId::EntropyIo, VenueId::LighterRh, VenueId::Arcus], 3e7),
            ("COIN".into(), vec![VenueId::Arcus, VenueId::LighterRh], 2e5),
        ];
        let merged = merge_discovered_candidates(&existing, disc_cr, disc_eq, &excluded, 2, 2);
        // ETH & SPY strictly excluded!
        assert!(!merged.iter().any(|c| c.symbol == "ETH" || c.symbol == "SPY"));
        // FIL preserved & enriched with Arcus!
        let fil = merged.iter().find(|c| c.symbol == "FIL").unwrap();
        assert!(fil.venues.contains(&VenueId::Arcus));
        // Crypto capped at 2 (FIL + ZEC, APT dropped), Equity capped at 2 (NVDA + COIN)
        assert_eq!(merged.iter().filter(|c| c.asset_class == AssetClass::Crypto).count(), 2);
        assert_eq!(merged.iter().filter(|c| c.asset_class == AssetClass::UsEquity).count(), 2);
        assert!(merged.iter().any(|c| c.symbol == "ZEC"));
        assert!(!merged.iter().any(|c| c.symbol == "APT"));
    }

    #[test]
    fn test_calc_passive_maker_px_never_crosses_book() {
        let mk_spec = |tick: f64, hl: bool| InstrumentSpec {
            venue: VenueId::Arcus,
            symbol: "AAVE".into(),
            venue_symbol: "AAVE-USD".into(),
            market_id: 1,
            price_decimals: 2,
            size_decimals: 2,
            tick_size: tick,
            step_size: 0.01,
            min_base: 0.01,
            min_notional: 10.0,
            maker_fee_bps: 0.0,
            taker_fee_bps: 4.5,
            max_leverage: 10.0,
            use_hl_sigfig: hl,
            tick_tiers: Vec::new(),
        };
        // Wide 10bp spread with tick=0.01 -> steps 1 tick inside ask/bid without crossing
        let wide_bbo = BboSnapshot {
            bid_px: 100.00,
            bid_sz: 10.0,
            ask_px: 100.10,
            ask_sz: 10.0,
            mid: 100.05,
            microprice: 100.05,
            spread_bps: 10.0,
            ofi: 0.0,
            last_update_us: 0,
        };
        let s_arc = mk_spec(0.01, false);
        assert!((calc_passive_maker_px(Side::Sell, &wide_bbo, &s_arc) - 100.09).abs() < 1e-9);
        assert!((calc_passive_maker_px(Side::Buy, &wide_bbo, &s_arc) - 100.01).abs() < 1e-9);

        // Tight 2bp spread -> joins ask/bid directly
        let tight_bbo = BboSnapshot {
            bid_px: 100.00,
            bid_sz: 10.0,
            ask_px: 100.02,
            ask_sz: 10.0,
            mid: 100.01,
            microprice: 100.01,
            spread_bps: 2.0,
            ofi: 0.0,
            last_update_us: 0,
        };
        assert!((calc_passive_maker_px(Side::Sell, &tight_bbo, &s_arc) - 100.02).abs() < 1e-9);
        assert!((calc_passive_maker_px(Side::Buy, &tight_bbo, &s_arc) - 100.00).abs() < 1e-9);

        // HL sigfig (tick_size == 0.0) -> uses effective_tick to step 1 ULP inside wide 10bp spread,
        // and joins BBO directly on tight 2bp spread without crossing!
        let s_hl = mk_spec(0.0, true);
        assert!((calc_passive_maker_px(Side::Sell, &wide_bbo, &s_hl) - 100.09).abs() < 1e-6);
        assert!((calc_passive_maker_px(Side::Buy, &wide_bbo, &s_hl) - 100.01).abs() < 1e-6);
        assert!((calc_passive_maker_px(Side::Sell, &tight_bbo, &s_hl) - 100.02).abs() < 1e-6);
        assert!((calc_passive_maker_px(Side::Buy, &tight_bbo, &s_hl) - 100.00).abs() < 1e-6);
    }

    #[test]
    fn test_positive_basis_taker_fallback_on_maker_open() {
        // CASHCAT-like windfall: +23.5bp basis vs HL(4.5) + LRH(0.0) = 9.0bp RT fee + 3.0bp buf = 12.0bp -> ALLOW!
        assert!(should_fallback_to_taker_open(
            100.235, 100.0, 4.5, 0.0, 4.0, 3.0, 15.0, 3.0
        ));
        // Marginal +10bp basis vs 9.0bp RT fee + 3.0bp buf = 12.0bp -> REJECT (keep waiting on Maker)
        assert!(!should_fallback_to_taker_open(
            100.10, 100.0, 4.5, 0.0, 4.0, 3.0, 15.0, 3.0
        ));
        // Wide spread (18bp > 15bp) -> REJECT even with big basis
        assert!(!should_fallback_to_taker_open(
            100.25, 100.0, 4.5, 0.0, 18.0, 3.0, 15.0, 3.0
        ));
        // Negative buffer disables fallback cleanly
        assert!(!should_fallback_to_taker_open(
            100.50, 100.0, 4.5, 0.0, 2.0, 2.0, 15.0, -1.0
        ));
    }

    #[test]
    fn test_basis_carry_hybrid_unlocks_positive_basis_with_tailwind_funding() {
        let mut cfg = test_cfg();
        cfg.maker_exec_enabled = true;
        cfg.basis_entry_min_net_bps = 12.0;
        cfg.basis_entry_min_live_apr_pct = 5.0;
        cfg.basis_entry_min_hist_apr_pct = 0.0;

        // Moderate +10% APR (< 20% min_entry_apr) BUT huge +20bp positive basis on Bulk(0bp Maker) <-> Lighter(0bp Taker)!
        let blk_f = VenueFundingData {
            live_apr_pct: 12.0,
            avg24_apr_pct: 8.0,
            avg72_apr_pct: 6.0,
            vol_24h_usd: Some(500_000.0),
            has_hist: true,
        };
        let lm_f = VenueFundingData {
            live_apr_pct: 2.0,
            avg24_apr_pct: 2.0,
            avg72_apr_pct: 2.0,
            vol_24h_usd: None,
            has_hist: true,
        };
        let q = score_carry_pair_with_exec(
            &cfg,
            "ANT",
            AssetClass::Crypto,
            VenueId::Bulk,
            VenueId::LighterMain,
            &blk_f,
            &lm_f,
            100.20,
            100.22,
            99.99,
            100.00,
            2.0,
            1.0,
            5_000.0,
            5_000.0,
            0.0, // Bulk 0bp Maker!
            3.5,
            0.0,
            0.0, // Lighter 0bp Taker!
        );
        assert!(q.eligible, "basis-carry hybrid should unlock, got reason={}", q.reason);
        assert!(q.reason.starts_with("ok_basis"), "reason={}", q.reason);
        assert_eq!(q.maker_leg, Some(VenueId::Bulk));
        assert!((q.roundtrip_fee_bps - 0.0).abs() < 1e-9);
        assert_eq!(q.payback_hours, 0.0);

        // If funding is negative tailwind (live_apr = -2%), even wide basis must be rejected!
        let neg_blk = VenueFundingData {
            live_apr_pct: 0.0,
            ..blk_f
        };
        let q_neg = score_carry_pair_with_exec(
            &cfg,
            "ANT",
            AssetClass::Crypto,
            VenueId::Bulk,
            VenueId::LighterMain,
            &neg_blk,
            &lm_f,
            100.25,
            100.27,
            99.99,
            100.00,
            2.0,
            1.0,
            5_000.0,
            5_000.0,
            0.0,
            3.5,
            0.0,
            0.0,
        );
        assert!(!q_neg.eligible);
    }

    #[test]
    fn test_dynamic_capital_balance_bonus_and_rebalance_plan() {
        // Idle pool pair (85%, 90%) gets strong positive bonus vs tight pair (36%, 90%)
        let idle_bonus = capital_balance_adjustment_apr(Some(0.85), Some(0.90), 8.0);
        let tight_pen = capital_balance_adjustment_apr(Some(0.36), Some(0.90), 8.0);
        assert!(idle_bonus > 5.0 && idle_bonus <= 8.0, "idle_bonus={idle_bonus}");
        assert!(tight_pen < -3.0 && tight_pen >= -8.0, "tight_pen={tight_pen}");

        // Rebalance advisor recommends moving surplus USDC from idle PopDEX/Bulk to congested Lighter
        let pools = vec![
            (VenueId::PopDex, 850.0, 800.0, 0.94),
            (VenueId::Bulk, 440.0, 400.0, 0.91),
            (VenueId::Arcus, 730.0, 550.0, 0.75),
            (VenueId::LighterMain, 410.0, 145.0, 0.35),
            (VenueId::LighterRh, 445.0, 140.0, 0.31),
        ];
        let plan = compute_pool_rebalance_plan(&pools);
        assert!(!plan.is_empty(), "expected actionable rebalance advice");
        assert!(plan.iter().all(|a| a.amount_usd >= 50.0));
        assert!(plan
            .iter()
            .any(|a| a.from_venue == VenueId::PopDex && matches!(a.to_venue, VenueId::LighterRh | VenueId::LighterMain)));
    }

    #[test]
    fn test_p0_depth_aware_maker_choice_prefers_thin_book_over_fee_diff() {
        // TRUMP regression: HL saves 3.0bp fee (4.5-1.5) with deep 0.0bp L2 impact & 0.5bp spread,
        // while PopDEX saves 2.2bp fee (3.2-1.0) BUT suffers 6.7bp L2 Taker impact & 4.0bp spread!
        // Depth-aware selector MUST pick PopDEX (short=true) as passive Maker so HL absorbs the instant Taker hedge!
        assert_eq!(
            choose_maker_leg_with_impact(
                VenueId::PopDex,
                VenueId::HlMain,
                1.0,
                3.2,
                1.5,
                4.5,
                4.0,
                0.5,
                6.7,
                0.0,
            ),
            Some(true)
        );
    }

    #[test]
    fn test_p1_two_sided_extreme_bleeding_leg_discount_and_fast_payback_cap() {
        let mut cfg = test_cfg();
        cfg.maker_exec_enabled = true;
        cfg.max_payback_hours = 48.0;

        // Stable pair: short HL +95%, long PopDEX 0% (bleeding_leg = 0%)
        let stable_s = VenueFundingData {
            live_apr_pct: 95.0,
            avg24_apr_pct: 60.0,
            avg72_apr_pct: 50.0,
            vol_24h_usd: Some(2_000_000.0),
            has_hist: true,
        };
        let stable_l = VenueFundingData {
            live_apr_pct: 0.0,
            avg24_apr_pct: 0.0,
            avg72_apr_pct: 0.0,
            vol_24h_usd: Some(2_000_000.0),
            has_hist: true,
        };
        // Two-sided extreme ONDO-like pair: short PopDEX -70% (bleeding 70%!), long HL -165% (net +95%)
        let extreme_s = VenueFundingData {
            live_apr_pct: -70.0,
            avg24_apr_pct: -40.0,
            avg72_apr_pct: -30.0,
            vol_24h_usd: Some(2_000_000.0),
            has_hist: true,
        };
        let extreme_l = VenueFundingData {
            live_apr_pct: -165.0,
            avg24_apr_pct: -100.0,
            avg72_apr_pct: -80.0,
            vol_24h_usd: Some(2_000_000.0),
            has_hist: true,
        };
        let q_stable = score_carry_pair_with_exec(
            &cfg, "TRUMP", AssetClass::Crypto, VenueId::HlMain, VenueId::PopDex,
            &stable_s, &stable_l, 1.0, 1.0002, 1.0, 1.0002, 2.0, 2.0, 5000.0, 5000.0,
            1.5, 4.5, 1.0, 3.2,
        );
        let q_extreme = score_carry_pair_with_exec(
            &cfg, "ONDO", AssetClass::Crypto, VenueId::PopDex, VenueId::HlMain,
            &extreme_s, &extreme_l, 1.0, 1.0002, 1.0, 1.0002, 2.0, 2.0, 5000.0, 5000.0,
            1.0, 3.2, 1.5, 4.5,
        );
        assert!(q_stable.score_apr_pct > q_extreme.score_apr_pct * 1.35, "stable={} vs extreme={}", q_stable.score_apr_pct, q_extreme.score_apr_pct);

        // If two-sided extreme also has slow payback (> 12h, e.g. -5bp entry + 9.4bp fee = 14.4bp on ~75% APR => ~16.8h), REJECT!
        let q_extreme_slow = score_carry_pair_with_exec(
            &cfg, "ONDO", AssetClass::Crypto, VenueId::PopDex, VenueId::HlMain,
            &extreme_s, &extreme_l, 0.9995, 0.9997, 1.0, 1.0002, 2.0, 2.0, 5000.0, 5000.0,
            1.0, 3.2, 1.5, 4.5,
        );
        assert!(!q_extreme_slow.eligible, "expected payback>12h rejection, got {}", q_extreme_slow.reason);
    }

    #[test]
    fn test_wlfi_deep_bleeding_leg_and_gross_abs_funding_penalty() {
        let mut cfg = test_cfg();
        cfg.maker_exec_enabled = true;
        cfg.position_notional_usd = 450.0;
        cfg.high_apr_notional_usd = 580.0;
        cfg.low_apr_notional_usd = 300.0;
        cfg.min_entry_apr_pct = 25.0;
        cfg.min_hist_apr_pct = 15.0;
        cfg.max_entry_adverse_basis_bps = 0.0;
        cfg.max_payback_hours = 24.0;

        // 1. WLFI regression: short HL -142% / long Arcus -171% (live +29%, gross 313%, positive +15.8bp basis!)
        //    Must be heavily discounted AND rejected by hard bleeding-leg ceiling (>120%).
        let wlfi_s = VenueFundingData {
            live_apr_pct: -142.0,
            avg24_apr_pct: -120.0,
            avg72_apr_pct: -100.0,
            vol_24h_usd: Some(10_000_000.0),
            has_hist: true,
        };
        let wlfi_l = VenueFundingData {
            live_apr_pct: -171.0,
            avg24_apr_pct: -144.0,
            avg72_apr_pct: -120.0,
            vol_24h_usd: Some(10_000_000.0),
            has_hist: true,
        };
        let q_wlfi = score_carry_pair_with_exec(
            &cfg, "WLFI", AssetClass::Crypto, VenueId::HlMain, VenueId::Arcus,
            &wlfi_s, &wlfi_l, 0.006008, 0.006010, 0.005998, 0.006000, 3.0, 3.0, 5000.0, 5000.0,
            1.5, 4.5, 1.5, 4.5,
        );
        assert!(!q_wlfi.eligible, "WLFI -142%/-171% must be rejected, got {}", q_wlfi.reason);
        assert!(q_wlfi.reason.starts_with("bleed_leg>120%"), "reason={}", q_wlfi.reason);
        assert!(q_wlfi.score_apr_pct < 10.0, "expected heavy score discount, got {}", q_wlfi.score_apr_pct);

        // 2. Deep negative short leg (-55%) with thin spread (+30% < 55%*0.60=33%) => rejected by bleed_ratio!
        let thin_s = VenueFundingData {
            live_apr_pct: -55.0,
            avg24_apr_pct: -50.0,
            avg72_apr_pct: -45.0,
            vol_24h_usd: Some(5_000_000.0),
            has_hist: true,
        };
        let thin_l = VenueFundingData {
            live_apr_pct: -85.0,
            avg24_apr_pct: -75.0,
            avg72_apr_pct: -68.0,
            vol_24h_usd: Some(5_000_000.0),
            has_hist: true,
        };
        let q_thin = score_carry_pair_with_exec(
            &cfg, "THIN", AssetClass::Crypto, VenueId::HlMain, VenueId::Arcus,
            &thin_s, &thin_l, 1.001, 1.0012, 1.000, 1.0002, 2.0, 2.0, 5000.0, 5000.0,
            1.5, 4.5, 1.5, 4.5,
        );
        assert!(!q_thin.eligible, "thin bleed ratio must be rejected, got {}", q_thin.reason);
        assert!(q_thin.reason.starts_with("bleed_ratio"), "reason={}", q_thin.reason);

        // 3. Symmetric positive extreme: short +170% / long +140% (long leg bleeds +140%!) => rejected!
        let pos_s = VenueFundingData {
            live_apr_pct: 170.0,
            avg24_apr_pct: 150.0,
            avg72_apr_pct: 140.0,
            vol_24h_usd: Some(5_000_000.0),
            has_hist: true,
        };
        let pos_l = VenueFundingData {
            live_apr_pct: 140.0,
            avg24_apr_pct: 120.0,
            avg72_apr_pct: 110.0,
            vol_24h_usd: Some(5_000_000.0),
            has_hist: true,
        };
        let q_pos_ext = score_carry_pair_with_exec(
            &cfg, "POSEXT", AssetClass::Crypto, VenueId::HlMain, VenueId::Arcus,
            &pos_s, &pos_l, 1.001, 1.0012, 1.000, 1.0002, 2.0, 2.0, 5000.0, 5000.0,
            1.5, 4.5, 1.5, 4.5,
        );
        assert!(!q_pos_ext.eligible && q_pos_ext.reason.starts_with("bleed_leg>120%"));

        // 4. Progressive score discount & size cap at identical +65% net spread:
        //    clean (+25% / -40%, bleed 0%) > mid (-55% / -120%, bleed 55%) > deep (-95% / -160%, bleed 95%)
        let mk = |sl: f64, ll: f64| {
            let sf = VenueFundingData {
                live_apr_pct: sl, avg24_apr_pct: sl, avg72_apr_pct: sl,
                vol_24h_usd: Some(5_000_000.0), has_hist: true,
            };
            let lf = VenueFundingData {
                live_apr_pct: ll, avg24_apr_pct: ll, avg72_apr_pct: ll,
                vol_24h_usd: Some(5_000_000.0), has_hist: true,
            };
            score_carry_pair_with_exec(
                &cfg, "TEST", AssetClass::Crypto, VenueId::HlMain, VenueId::Arcus,
                &sf, &lf, 1.0012, 1.0014, 1.000, 1.0002, 2.0, 2.0, 5000.0, 5000.0,
                1.5, 4.5, 1.5, 4.5,
            )
        };
        let q_clean = mk(25.0, -40.0);
        let q_mid = mk(-55.0, -120.0);
        let q_deep = mk(-95.0, -160.0);
        assert!(q_clean.eligible && q_mid.eligible && q_deep.eligible);
        assert!(q_clean.score_apr_pct > q_mid.score_apr_pct * 1.8, "clean={} mid={}", q_clean.score_apr_pct, q_mid.score_apr_pct);
        assert!(q_mid.score_apr_pct > q_deep.score_apr_pct * 1.4, "mid={} deep={}", q_mid.score_apr_pct, q_deep.score_apr_pct);
        // Clean >=60% APR gets high tier ($580), while deep-bleed (>=50%) is capped to low tier ($300)!
        assert!((q_clean.target_notional_usd - 580.0).abs() < 1e-6);
        assert!((q_mid.target_notional_usd - 300.0).abs() < 1e-6);
        assert!((q_deep.target_notional_usd - 300.0).abs() < 1e-6);
    }

    #[test]
    fn test_p1_synthetic_cross_margin_liq_fallback_and_top_of_hour_lock() {
        let cfg = test_cfg();
        let opened = 1_700_000_000_000_000i64;
        let pos = CarryPosition {
            symbol: "STRK".into(),
            short_venue: VenueId::Arcus,
            long_venue: VenueId::LighterMain,
            qty: 6000.0,
            notional_usd: 300.0,
            short_entry_px: 0.05,
            long_entry_px: 0.05,
            entry_basis_bps: 5.0,
            roundtrip_fee_bps: 4.0,
            opened_ts_us: opened,
            last_update_ts_us: opened,
            last_live_apr_pct: 40.0,
            last_hist24_apr_pct: 30.0,
            last_hist72_apr_pct: 25.0,
            last_exit_basis_bps: 0.0,
            est_cum_funding_usd: 0.50,
            short_move_pct: 0.0,
            min_liq_dist_pct: None,
            min_venue_free_ratio: None,
            stale_live_streak: 6,
            severe_flip_streak: 0,
            last_trade_ts_us: 0,
            position_id: String::new(),
            version: 1,
        };
        // Arcus returns liq_px = None, free_usd = $510 on $300 leg => synthetic 170% liq dist (healthy HOLD!)
        let (d_ok, s_ok) = evaluate_single_leg_safety_with_collateral(
            &cfg, &pos, Some(0.05), Some(0.05), None, None, Some(0.75), Some(0.65), Some(510.0), Some(550.0)
        );
        assert_eq!(d_ok, ExitDecision::Hold);
        assert!((s_ok.min_liq_dist_pct.unwrap() - 170.0).abs() < 0.1);

        // If Arcus free_usd shrinks to $120 on $300 short leg => synthetic 40% < 45% => liq_distance_guard fires!
        let (d_bad, s_bad) = evaluate_single_leg_safety_with_collateral(
            &cfg, &pos, Some(0.05), Some(0.05), None, None, Some(0.30), Some(0.65), Some(120.0), Some(550.0)
        );
        assert_eq!(d_bad, ExitDecision::Exit("liq_distance_guard"));
        assert!((s_bad.min_liq_dist_pct.unwrap() - 40.0).abs() < 0.1);

        // Top-of-hour (:55) positive-funding lock: holds soft apr_decay at :55, exits at :02,
        // and NEVER delays emergency funding_flip!
        let base_hour_us = (opened / 3_600_000_000 + 25) * 3_600_000_000;
        let t_55 = base_hour_us + 55 * 60 * 1_000_000;
        let t_02 = base_hour_us + 3600 * 1_000_000 + 2 * 60 * 1_000_000;
        assert!(is_top_of_hour_funding_window(t_55));
        assert!(!is_top_of_hour_funding_window(t_02));
        assert_eq!(
            evaluate_carry_exit(&cfg, &pos, t_55, 3.0, 4.0, 0.0, None, false),
            ExitDecision::Hold
        );
        assert_eq!(
            evaluate_carry_exit(&cfg, &pos, t_02, 3.0, 4.0, 0.0, None, false),
            ExitDecision::Exit("apr_decay")
        );
        assert_eq!(
            evaluate_carry_exit(&cfg, &pos, t_55, -15.0, -5.0, 0.0, None, false),
            ExitDecision::Exit("funding_flip")
        );
    }

    #[test]
    fn test_p0_soft_close_maker_basis_guard_blocks_snipe_and_loss() {
        let cfg = toml::from_str::<CarryStrategyConfig>("").unwrap();
        let pos = CarryPosition {
            symbol: "ZRO".into(),
            short_venue: VenueId::HlMain,
            long_venue: VenueId::PopDex,
            qty: 300.0,
            notional_usd: 220.0,
            short_entry_px: 0.72,
            long_entry_px: 0.7195,
            entry_basis_bps: 7.0,
            roundtrip_fee_bps: 7.6,
            opened_ts_us: 0,
            last_update_ts_us: 0,
            last_live_apr_pct: 0.5,
            last_hist24_apr_pct: 1.5,
            last_hist72_apr_pct: 2.0,
            last_exit_basis_bps: 0.0,
            est_cum_funding_usd: 0.0,
            short_move_pct: 0.0,
            min_liq_dist_pct: None,
            min_venue_free_ratio: None,
            stale_live_streak: 6,
            severe_flip_streak: 0,
            last_trade_ts_us: 0,
            position_id: String::new(),
            version: 1,
        };
        // apr_decay while non-inverted & < 72h -> net_floor = -2.0 + 7.6 - 7.0 = -1.4bp
        let min_b = soft_close_min_basis_bps(&cfg, &pos, "apr_decay", 24.0, 0.0);
        assert!((min_b - (-1.4)).abs() < 1e-6);
        let guard = MakerBasisGuard::SoftClose {
            min_close_basis_bps: min_b,
            target_close_basis_bps: soft_close_target_basis_bps(min_b),
        };
        // Healthy anchor +2.0bp passes
        assert!(maker_basis_guard_ok(guard, &cfg, 2.0, 0.5, None));
        // Sudden 3bp toxic snipe (anchor +2.0bp -> -1.0bp) MUST abort immediately (>= 2.5bp drift)!
        assert!(!maker_basis_guard_ok(guard, &cfg, -1.0, 1.2, Some(2.0)));
        // Even if above floor (anchor +10.0bp -> +7.0bp = 3.0bp drop), 2.5bp anti-snipe cancels!
        assert!(!maker_basis_guard_ok(guard, &cfg, 7.0, 1.2, Some(10.0)));
        // Benign 1.5bp wiggle stays alive
        assert!(maker_basis_guard_ok(guard, &cfg, 0.5, 1.2, Some(2.0)));
    }

    #[test]
    fn test_plan1_basis_targeted_maker_and_hist_payback_and_carveout() {
        let mut cfg = toml::from_str::<CarryStrategyConfig>(
            "maker_exec_enabled = true\nmax_entry_adverse_basis_bps = 0.0\nmax_payback_hours = 24.0\n",
        )
        .unwrap();
        // Normal 7.6bp RT pair with hist < 45% requires >= 0.0bp;
        // durable hist >= 45% allows -3.5bp; hist >= 60% (or idle pool + hist >= 45%) allows -4.0bp!
        assert_eq!(effective_max_entry_adverse_basis_bps(&cfg, 7.6, 40.0), 0.0);
        assert_eq!(effective_max_entry_adverse_basis_bps(&cfg, 7.6, 50.0), 3.5);
        assert_eq!(effective_max_entry_adverse_basis_bps(&cfg, 4.5, 65.0), 4.0);
        assert_eq!(effective_max_entry_adverse_basis_bps(&cfg, 4.5, 30.0), 0.0);
        // Idle pool + hist >= 45% lifts to 4.0bp, while bleeding leg > 40% or high fee > 10bp NEVER relaxes!
        assert_eq!(effective_max_entry_adverse_basis_bps_for_pool(&cfg, 6.4, 48.0, 0.0, true), 4.0);
        assert_eq!(effective_max_entry_adverse_basis_bps_for_pool(&cfg, 6.4, 65.0, 50.0, true), 0.0);
        assert_eq!(effective_max_entry_adverse_basis_bps_for_pool(&cfg, 12.0, 65.0, 0.0, true), 0.0);

        // Pulse trap (OP-style: live +90%, hist +15%, entry -1bp, fee 7.6bp) -> rejected by basis<0bp AND hist_pb>36h
        let sf = VenueFundingData {
            live_apr_pct: 90.0,
            avg24_apr_pct: 18.0,
            avg72_apr_pct: 10.0,
            has_hist: true,
            vol_24h_usd: Some(500_000.0),
        };
        let lf = VenueFundingData {
            live_apr_pct: 0.0,
            avg24_apr_pct: 0.0,
            avg72_apr_pct: 0.0,
            has_hist: true,
            vol_24h_usd: Some(500_000.0),
        };
        let q_pulse = score_carry_pair_with_exec_and_impact(
            &cfg,
            "OP",
            AssetClass::Crypto,
            VenueId::PopDex,
            VenueId::LighterMain,
            &sf,
            &lf,
            1.0001,
            1.0003,
            0.9999,
            1.0001,
            2.0,
            2.0,
            5000.0,
            5000.0,
            1.0,
            3.5,
            0.4,
            2.8,
            0.2,
            0.2,
        );
        assert!(!q_pulse.eligible, "pulse low-hist pair should be blocked: {:?}", q_pulse.reason);
        assert!(q_pulse.reason.starts_with("hist_pb>"), "expected hist_pb block, got {}", q_pulse.reason);

        // Negative basis (-1bp) on ordinary pair (hist < 45%) MUST still be blocked by basis<0.0bp
        let q_neg = score_carry_pair_with_exec_and_impact(
            &cfg,
            "ONDO",
            AssetClass::Crypto,
            VenueId::PopDex,
            VenueId::HlMain,
            &VenueFundingData { live_apr_pct: 60.0, avg24_apr_pct: 35.0, avg72_apr_pct: 30.0, has_hist: true, vol_24h_usd: Some(500_000.0) },
            &lf,
            0.9998,
            1.0000,
            0.9999,
            1.0000,
            2.0,
            1.0,
            5000.0,
            5000.0,
            1.0,
            3.5,
            1.5,
            4.5,
            0.2,
            0.2,
        );
        assert!(!q_neg.eligible);
        assert_eq!(q_neg.reason, "basis<0.0bp");

        // Basis-Targeted Maker pricing: hedge ask = 1.0000, Maker book = 0.9997 / 0.9998 (passive sell = -2bp!).
        // With target +1.0bp, must step passively UP to 1.0001 (+1.0bp, 3.0bp behind BBO <= 3.5bp limit)!
        let mut b2 = OrderBook::default();
        b2.apply_snapshot(vec![(0.9999, 5000.0)], vec![(1.0000, 5000.0)], 1);
        let bbo1 = BboSnapshot {
            bid_px: 0.9997,
            bid_sz: 1000.0,
            ask_px: 0.9998,
            ask_sz: 1000.0,
            mid: 0.99975,
            microprice: 0.99975,
            spread_bps: 1.0,
            ofi: 0.0,
            last_update_us: now_us(),
        };
        let spec1 = InstrumentSpec {
            venue: VenueId::PopDex,
            symbol: "ONDO".into(),
            venue_symbol: "ONDOUSDT".into(),
            market_id: 1,
            price_decimals: 4,
            size_decimals: 1,
            tick_size: 0.0001,
            step_size: 1.0,
            min_base: 1.0,
            min_notional: 5.0,
            maker_fee_bps: 1.0,
            taker_fee_bps: 3.5,
            max_leverage: 10.0,
            use_hl_sigfig: false,
            tick_tiers: Vec::new(),
        };
        let guard = MakerBasisGuard::Open {
            min_entry_basis_bps: 0.0,
            target_entry_basis_bps: 1.0,
        };
        let qpx = calc_basis_targeted_maker_px(
            VenueId::PopDex,
            Side::Sell,
            &bbo1,
            &spec1,
            VenueId::HlMain,
            Side::Buy,
            &b2,
            200.0,
            guard,
            1.0,
        )
        .expect("should place passively at +1.0bp");
        assert!((qpx - 1.0001).abs() < 1e-6, "expected 1.0001 (+1bp), got {qpx}");

        // If Maker BBO is 10bp below hedge (0.9990), even 0bp floor sits 10bp behind BBO (>6bp) -> skip cleanly (None)!
        let bbo_far = BboSnapshot {
            bid_px: 0.9989,
            bid_sz: 1000.0,
            ask_px: 0.9990,
            ask_sz: 1000.0,
            mid: 0.99895,
            microprice: 0.99895,
            spread_bps: 1.0,
            ofi: 0.0,
            last_update_us: now_us(),
        };
        assert!(calc_basis_targeted_maker_px(
            VenueId::PopDex,
            Side::Sell,
            &bbo_far,
            &spec1,
            VenueId::HlMain,
            Side::Buy,
            &b2,
            200.0,
            guard,
            1.0,
        )
        .is_none());
        cfg.max_entry_adverse_basis_bps = 0.0;
        assert!(!maker_basis_guard_ok(guard, &cfg, -0.9, 0.8, Some(1.0)));
    }

    #[test]
    fn test_p1_maker_assisted_exit_basis_unlocks_wide_spread_zombies() {
        let mut s_book = OrderBook::default();
        s_book.apply_snapshot(vec![(1.0000, 5000.0)], vec![(1.0002, 5000.0)], 1);
        // Wide-spread PopDEX book (20bp spread: bid 0.9990 / ask 1.0010, mid 1.0000)
        let mut l_book = OrderBook::default();
        l_book.apply_snapshot(vec![(0.9990, 5000.0)], vec![(1.0010, 5000.0)], 1);
        let spec_l = InstrumentSpec {
            venue: VenueId::PopDex,
            symbol: "ZRO".into(),
            venue_symbol: "ZRO".into(),
            market_id: 1,
            price_decimals: 4,
            size_decimals: 1,
            tick_size: 0.0001,
            step_size: 0.1,
            min_base: 1.0,
            min_notional: 5.0,
            maker_fee_bps: 1.0,
            taker_fee_bps: 4.0,
            max_leverage: 10.0,
            use_hl_sigfig: false,
            tick_tiers: Vec::new(),
        };
        // Dual-Taker exit looks hostile: (0.9990 / 1.0002 - 1) = -12.0bp (traps zombie!)
        let taker_exit = calc_maker_assisted_exit_basis_bps(
            VenueId::HlMain,
            VenueId::PopDex,
            &s_book,
            &l_book,
            None,
            Some(&spec_l),
            200.0,
            None,
            1.0,
        )
        .unwrap();
        assert!(taker_exit < -10.0);

        // Passive Maker on PopDEX long leg (sell @ ask 1.0010, buy HL @ ask 1.0002) = +8.0bp!
        let maker_exit = calc_maker_assisted_exit_basis_bps(
            VenueId::HlMain,
            VenueId::PopDex,
            &s_book,
            &l_book,
            None,
            Some(&spec_l),
            200.0,
            Some(false),
            1.0,
        )
        .unwrap();
        assert!(maker_exit > 6.0, "expected positive Maker-assisted exit basis, got {maker_exit}");
    }

    #[test]
    fn test_p1_venue_scoped_exclusion_unlocks_bulk_hl_while_isolating_vol() {
        let mut ex_v: HashMap<VenueId, HashSet<String>> = HashMap::new();
        for v in [VenueId::PopDex, VenueId::LighterMain, VenueId::LighterRh, VenueId::Arcus] {
            ex_v.insert(v, ["SOL".to_string()].into_iter().collect());
        }
        let disc_cr = vec![(
            "SOL".into(),
            vec![VenueId::HlMain, VenueId::PopDex, VenueId::LighterMain, VenueId::Arcus, VenueId::Bulk],
            1e9,
        )];
        let merged = merge_discovered_candidates_scoped(&[], disc_cr, vec![], &HashSet::new(), &ex_v, 10, 5);
        let sol = merged.iter().find(|c| c.symbol == "SOL").expect("SOL must be unlocked on HL+Bulk");
        assert_eq!(sol.venues, vec![VenueId::HlMain, VenueId::Bulk]);
    }

    #[test]
    fn test_delta_heal_grace_prevents_post_topup_ping_pong() {
        let t_topup = 1_700_000_000_000_000i64;
        // 7s after top-up (exact OP 07:51:38 incident!): PopDEX synced, Lighter stale -> MUST block!
        assert!(!should_allow_delta_heal(
            t_topup + 7_000_000,
            t_topup,
            t_topup + 6_000_000,
            t_topup - 8_000_000,
            false,
        ));
        // 100s after top-up, but one leg's REST snapshot is still pre-trade -> MUST block!
        assert!(!should_allow_delta_heal(
            t_topup + 100_000_000,
            t_topup,
            t_topup + 95_000_000,
            t_topup + 2_000_000,
            false,
        ));
        // 100s after top-up with active Maker execution in flight -> MUST block!
        assert!(!should_allow_delta_heal(
            t_topup + 100_000_000,
            t_topup,
            t_topup + 95_000_000,
            t_topup + 95_000_000,
            true,
        ));
        // 100s after top-up, BOTH venues freshly reconciled after trade, Maker idle -> ALLOW!
        assert!(should_allow_delta_heal(
            t_topup + 100_000_000,
            t_topup,
            t_topup + 95_000_000,
            t_topup + 95_000_000,
            false,
        ));
    }

    #[test]
    fn test_severe_flip_zombie_escape_and_high_fee_min_hold() {
        let cfg = test_cfg();
        let opened = 1_700_000_000_000_000i64;
        let base_hour_us = (opened / 3_600_000_000 + 25) * 3_600_000_000 + 10 * 60 * 1_000_000;

        // 1. WLFI severe persistent flip: live = -80.5%, hist24 STILL positive (+24%), streak >= 12 -> EXIT!
        let mut wlfi = CarryPosition {
            symbol: "WLFI".into(),
            short_venue: VenueId::HlMain,
            long_venue: VenueId::Arcus,
            qty: 50000.0,
            notional_usd: 300.0,
            short_entry_px: 0.006,
            long_entry_px: 0.006,
            entry_basis_bps: 15.8,
            roundtrip_fee_bps: 12.0,
            opened_ts_us: opened,
            last_update_ts_us: opened,
            last_live_apr_pct: -80.5,
            last_hist24_apr_pct: 24.0,
            last_hist72_apr_pct: 20.0,
            last_exit_basis_bps: -2.0,
            est_cum_funding_usd: -0.05,
            short_move_pct: 0.0,
            min_liq_dist_pct: None,
            min_venue_free_ratio: None,
            stale_live_streak: 11,
            severe_flip_streak: 0,
            last_trade_ts_us: opened,
            position_id: String::new(),
            version: 1,
        };
        // A long run of ordinary low APR does not establish severe inversion.
        wlfi.stale_live_streak = 73;
        wlfi.severe_flip_streak = 11;
        // Streak 11 (< 12) -> holds (waits for 60m confirmation)
        assert_eq!(
            evaluate_carry_exit(&cfg, &wlfi, base_hour_us, -80.5, 24.0, -2.0, None, false),
            ExitDecision::Hold
        );
        // Streak 12 -> triggers patient Maker `funding_flip_severe` (NOT a liquidation emergency!)
        wlfi.severe_flip_streak = 12;
        assert_eq!(
            evaluate_carry_exit(&cfg, &wlfi, base_hour_us, -80.5, 24.0, -2.0, None, false),
            ExitDecision::Exit("funding_flip_severe")
        );
        assert!(!is_emergency_exit_reason("funding_flip_severe"));
        assert!(!allow_taker_fallback_on_close("funding_flip_severe", true));

        // 2. ZRO zombie escape: 0.0% live & 0.0% hist24, net loss (-10bp) blocked by loss_guard_block,
        //    held 39.6h with streak=105 -> exits cleanly via `apr_decay_zombie` (Maker SoftClose, never dual-Taker)!
        let mut zro = wlfi.clone();
        zro.symbol = "ZRO".into();
        zro.roundtrip_fee_bps = 7.6;
        zro.entry_basis_bps = 0.0;
        zro.est_cum_funding_usd = 0.0;
        zro.stale_live_streak = 105;
        let t_20h = opened + 20 * 3_600_000_000 + 10 * 60 * 1_000_000;
        let t_40h = opened + 40 * 3_600_000_000 + 10 * 60 * 1_000_000;
        // Held 20h (< 24h) -> HOLD
        assert_eq!(
            evaluate_carry_exit(&cfg, &zro, t_20h, 0.0, 0.0, -5.0, None, false),
            ExitDecision::Hold
        );
        // Held 40h (>= 36h), exit basis -5bp (>= -6bp) -> EXIT `apr_decay_zombie`!
        assert_eq!(
            evaluate_carry_exit(&cfg, &zro, t_40h, 0.0, 0.0, -5.0, None, false),
            ExitDecision::Exit("apr_decay_zombie")
        );
        // Hostile book (< -6bp) defers zombie trigger cleanly so 0%-APR zombie waits for tight basis
        assert_eq!(
            evaluate_carry_exit(&cfg, &zro, t_40h, 0.0, 0.0, -8.0, None, false),
            ExitDecision::Hold
        );
        assert!(!is_emergency_exit_reason("apr_decay_zombie"));
        assert!(!allow_taker_fallback_on_close("apr_decay_zombie", true));
        assert!((soft_close_min_basis_bps(&cfg, &zro, "apr_decay_zombie", 40.0, 0.0) - (-5.0)).abs() < 1e-6);

        // 3. High-fee (>= 10bp RT, e.g. hl-main<->arcus 12bp) churn protection: requires 1.5x min_hold_hours (12h)
        let mut hf = wlfi.clone();
        hf.stale_live_streak = 2;
        hf.est_cum_funding_usd = 0.50; // net positive
        let t_9h = opened + 9 * 3_600_000_000 + 10 * 60 * 1_000_000;
        let t_13h = opened + 13 * 3_600_000_000 + 10 * 60 * 1_000_000;
        assert_eq!(
            evaluate_carry_exit(&cfg, &hf, t_9h, 2.0, 3.0, 0.0, None, false),
            ExitDecision::Hold
        );
        assert_eq!(
            evaluate_carry_exit(&cfg, &hf, t_13h, 2.0, 3.0, 0.0, None, false),
            ExitDecision::Exit("apr_decay")
        );
    }

    #[test]
    fn test_soft_close_maker_basis_targeting_and_smooth_floor() {
        let cfg = test_cfg();
        let mut pos = CarryPosition {
            symbol: "WLD".into(),
            short_venue: VenueId::HlMain,
            long_venue: VenueId::Arcus,
            qty: 300.0,
            notional_usd: 300.0,
            short_entry_px: 1.0,
            long_entry_px: 1.0,
            entry_basis_bps: 0.0,
            roundtrip_fee_bps: 12.0,
            opened_ts_us: 0,
            last_update_ts_us: 0,
            last_live_apr_pct: -8.0, // mildly negative (-15%..-5%)
            last_hist24_apr_pct: 1.0,
            last_hist72_apr_pct: 2.0,
            last_exit_basis_bps: -5.0,
            est_cum_funding_usd: 0.0,
            short_move_pct: 0.0,
            min_liq_dist_pct: None,
            min_venue_free_ratio: None,
            stale_live_streak: 8,
            severe_flip_streak: 0,
            last_trade_ts_us: 0,
            position_id: String::new(),
            version: 1,
        };
        // Patient stepped soft-close floors by bleeding severity (strictly protects earned funding!):
        // 1) Non-inverted (>= -5%) with large funding clamps tightly at -2.0bp (targets 0.0bp!)
        pos.last_live_apr_pct = 1.0;
        assert!((soft_close_min_basis_bps(&cfg, &pos, "apr_decay", 30.0, 25.0) - (-2.0)).abs() < 1e-6);
        assert!((soft_close_target_basis_bps(-2.0) - 0.0).abs() < 1e-6);
        // 2) Mildly negative (-15% <= APR < -5%) -> -3.0bp (target 0.0bp)
        pos.last_live_apr_pct = -8.0;
        assert!((soft_close_min_basis_bps(&cfg, &pos, "apr_decay", 30.0, 0.0) - (-3.0)).abs() < 1e-6);
        assert!((soft_close_target_basis_bps(-3.0) - 0.0).abs() < 1e-6);
        // 3) Moderately negative (-30% < APR < -15%, e.g. MORPHO -24%) -> -5.0bp (target -2.0bp)
        pos.last_live_apr_pct = -24.0;
        assert!((soft_close_min_basis_bps(&cfg, &pos, "apr_decay", 39.0, 0.0) - (-5.0)).abs() < 1e-6);
        assert!((soft_close_target_basis_bps(-5.0) - (-2.0)).abs() < 1e-6);
        // 4) Deeply negative (<= -30%) -> -7.0bp (target -4.0bp); stale non-bleeding (>= 72h) -> -4.0bp
        pos.last_live_apr_pct = -35.0;
        assert!((soft_close_min_basis_bps(&cfg, &pos, "apr_decay", 30.0, 0.0) - (-7.0)).abs() < 1e-6);
        pos.last_live_apr_pct = 0.0;
        assert!((soft_close_min_basis_bps(&cfg, &pos, "apr_decay", 75.0, 0.0) - (-4.0)).abs() < 1e-6);
        assert!((soft_close_target_basis_bps(-4.0) - (-1.0)).abs() < 1e-6);
        // 5) Patient funding_flip floors scale gently with bleed rate (NEVER -15bp / NEVER Taker dump!)
        pos.last_live_apr_pct = -15.0;
        assert!((soft_close_min_basis_bps(&cfg, &pos, "funding_flip", 30.0, 0.0) - (-2.5)).abs() < 1e-6);
        pos.last_live_apr_pct = -45.0;
        assert!((soft_close_min_basis_bps(&cfg, &pos, "funding_flip_severe", 30.0, 0.0) - (-4.5)).abs() < 1e-6);
        pos.last_live_apr_pct = -80.0;
        assert!((soft_close_min_basis_bps(&cfg, &pos, "funding_flip_severe", 30.0, 0.0) - (-7.0)).abs() < 1e-6);
        assert!((soft_close_target_basis_bps(12.0) - 12.0).abs() < 1e-6);
        // 6) Taker-only pair basis deferral gate: funding_flip waits on wide basis, liq_distance_guard bypasses
        assert!(should_defer_taker_close_wide_basis("funding_flip", -10.5, -2.5));
        assert!(!should_defer_taker_close_wide_basis("funding_flip", -1.5, -2.5));
        assert!(!should_defer_taker_close_wide_basis("liq_distance_guard", -30.0, -2.5));

        // SoftClose basis targeting (WLD regression + positive-seeking target):
        let mut b2 = OrderBook::default();
        b2.apply_snapshot(vec![(0.9999, 5000.0)], vec![(1.0000, 5000.0)], 1);
        let bbo1 = BboSnapshot {
            bid_px: 0.9989,
            bid_sz: 1000.0,
            ask_px: 0.9990, // -10bp vs hedge buy ask 1.0000
            ask_sz: 1000.0,
            mid: 0.99895,
            microprice: 0.99895,
            spread_bps: 1.0,
            ofi: 0.0,
            last_update_us: now_us(),
        };
        let spec1 = InstrumentSpec {
            venue: VenueId::Arcus,
            symbol: "WLD".into(),
            venue_symbol: "WLD-USD".into(),
            market_id: 1,
            price_decimals: 4,
            size_decimals: 1,
            tick_size: 0.0001,
            step_size: 0.1,
            min_base: 1.0,
            min_notional: 5.0,
            maker_fee_bps: 1.5,
            taker_fee_bps: 4.5,
            max_leverage: 10.0,
            use_hl_sigfig: false,
            tick_tiers: Vec::new(),
        };
        let guard = MakerBasisGuard::SoftClose {
            min_close_basis_bps: -6.0,
            target_close_basis_bps: soft_close_target_basis_bps(-6.0), // -3.0bp
        };
        // BBO at -10bp: target (-3bp = 0.9997) is 7bp behind BBO (> 3.5bp), so falls back to floor (-6bp = 0.9994, 4bp <= 6bp)
        let qpx = calc_basis_targeted_maker_px(
            VenueId::Arcus,
            Side::Sell,
            &bbo1,
            &spec1,
            VenueId::HlMain,
            Side::Buy,
            &b2,
            300.0,
            guard,
            1.0,
        )
        .expect("SoftClose should step passively to -6bp floor");
        assert!((qpx - 0.9994).abs() < 1e-6, "expected 0.9994 (-6bp), got {qpx}");

        // BBO at -5bp (ask = 0.9995, already above -6bp floor): MUST actively step passively UP to target -3bp (0.9997, +2bp <= 3.5bp)!
        let bbo_mid = BboSnapshot {
            bid_px: 0.9994,
            bid_sz: 1000.0,
            ask_px: 0.9995,
            ask_sz: 1000.0,
            mid: 0.99945,
            microprice: 0.99945,
            spread_bps: 1.0,
            ofi: 0.0,
            last_update_us: now_us(),
        };
        let qpx_target = calc_basis_targeted_maker_px(
            VenueId::Arcus,
            Side::Sell,
            &bbo_mid,
            &spec1,
            VenueId::HlMain,
            Side::Buy,
            &b2,
            300.0,
            guard,
            1.0,
        )
        .expect("SoftClose should actively target -3bp when within 3.5bp behind BBO");
        assert!((qpx_target - 0.9997).abs() < 1e-6, "expected 0.9997 (-3bp), got {qpx_target}");

        // If passive BBO already beats target (ask = 1.0002 -> +2bp >= -3bp), keep BBO directly (no degradation)!
        let bbo_good = BboSnapshot {
            bid_px: 1.0001,
            bid_sz: 1000.0,
            ask_px: 1.0002,
            ask_sz: 1000.0,
            mid: 1.00015,
            microprice: 1.00015,
            spread_bps: 1.0,
            ofi: 0.0,
            last_update_us: now_us(),
        };
        let qpx_good = calc_basis_targeted_maker_px(
            VenueId::Arcus,
            Side::Sell,
            &bbo_good,
            &spec1,
            VenueId::HlMain,
            Side::Buy,
            &b2,
            300.0,
            guard,
            1.0,
        )
        .unwrap();
        assert!((qpx_good - 1.0002).abs() < 1e-6);
    }

    #[test]
    fn test_close_basis_thin_book_defer_and_zero_wait_partial_fill_policy() {
        // 1. ALL non-liquidation exits (including funding_flip!) defer when Taker hedge L2 impact > 4.0bp
        for reason in [
            "apr_decay",
            "apr_decay_live",
            "apr_decay_zombie",
            "smart_rotation",
            "basis_take_profit",
            "low_apr_take_profit",
            "funding_flip",
            "funding_flip_severe",
        ] {
            assert!(should_defer_soft_close_thin_book(reason, 4.1));
            assert!(should_defer_soft_close_thin_book(reason, 25.0));
            assert!(should_defer_soft_close_thin_book(reason, f64::NAN));
            assert!(!should_defer_soft_close_thin_book(reason, 4.0));
            assert!(!should_defer_soft_close_thin_book(reason, 1.5));
        }
        // Only genuine liquidation-safety emergencies bypass thin-book deferral
        for emergency in [
            "short_squeeze_guard",
            "long_crash_guard",
            "liq_distance_guard",
            "low_venue_margin_guard",
        ] {
            assert!(!should_defer_soft_close_thin_book(emergency, 15.0));
            assert!(!should_defer_soft_close_thin_book(emergency, 25.0));
        }

        // 2. Zero-wait partial fill resting policy:
        //    - Tiny dust sliver below min_hedge_notional keeps resting;
        //    - Any hedgeable partial fill returns false -> 0ms instant hedge + parallel async cancel!
        assert!(should_keep_resting_on_partial_fill(5.0, 200.0, 5.0, 12.5));
        assert!(!should_keep_resting_on_partial_fill(45.0, 200.0, 45.0, 12.5));
        assert!(!should_keep_resting_on_partial_fill(199.5, 200.0, 9.0, 12.5));
        assert!(!should_keep_resting_on_partial_fill(5.0, 200.0, 5.0, 0.0));
    }

    #[test]
    fn test_dynamic_negative_basis_unlocks_mon_idle_pool_and_maker_skip_cooldown() {
        let mut cfg = test_cfg();
        cfg.maker_exec_enabled = true;
        cfg.max_entry_adverse_basis_bps = 0.0;
        cfg.max_payback_hours = 24.0;

        // MON (PopDEX -> Bulk): live +88.7%, hist +65.7%, basis = -3.2bp, Bulk Maker 0bp + PopDEX Taker 3.2bp = 6.4bp RT
        let sf = VenueFundingData {
            live_apr_pct: 88.7,
            avg24_apr_pct: 68.0,
            avg72_apr_pct: 61.4,
            has_hist: true,
            vol_24h_usd: Some(2_000_000.0),
        };
        let lf = VenueFundingData {
            live_apr_pct: 0.0,
            avg24_apr_pct: 0.0,
            avg72_apr_pct: 0.0,
            has_hist: true,
            vol_24h_usd: Some(2_000_000.0),
        };
        // Effective short bid = 0.99968, long mid = 1.00000 -> basis = -3.2bp
        let q_mon = score_carry_pair_with_exec_impact_and_pool(
            &cfg,
            "MON",
            AssetClass::Crypto,
            VenueId::PopDex,
            VenueId::Bulk,
            &sf,
            &lf,
            0.99968,
            0.99988,
            0.99990,
            1.00010,
            2.0,
            2.0,
            5000.0,
            5000.0,
            1.0,
            3.2,
            0.0,
            3.5,
            0.2,
            0.2,
            true,
        );
        assert!(q_mon.eligible, "MON -3.2bp on idle Bulk/PopDEX should unlock, got {}", q_mon.reason);
        assert!((q_mon.max_adverse_basis_bps - 4.0).abs() < 1e-6);

        // -3.8bp with hist = 50% (< 60%): blocked without idle pool (> 3.5bp), unlocked WITH idle pool (<= 4.0bp)!
        let sf_50 = VenueFundingData {
            live_apr_pct: 80.0,
            avg24_apr_pct: 50.0,
            avg72_apr_pct: 50.0,
            has_hist: true,
            vol_24h_usd: Some(2_000_000.0),
        };
        let q_no_idle = score_carry_pair_with_exec_impact_and_pool(
            &cfg, "MON", AssetClass::Crypto, VenueId::PopDex, VenueId::Bulk,
            &sf_50, &lf, 0.99962, 0.99982, 0.99990, 1.00010, 2.0, 2.0, 5000.0, 5000.0,
            1.0, 3.2, 0.0, 3.5, 0.2, 0.2, false,
        );
        assert!(!q_no_idle.eligible && q_no_idle.reason == "basis<-3.5bp", "got {}", q_no_idle.reason);

        let q_idle = score_carry_pair_with_exec_impact_and_pool(
            &cfg, "MON", AssetClass::Crypto, VenueId::PopDex, VenueId::Bulk,
            &sf_50, &lf, 0.99962, 0.99982, 0.99990, 1.00010, 2.0, 2.0, 5000.0, 5000.0,
            1.0, 3.2, 0.0, 3.5, 0.2, 0.2, true,
        );
        assert!(q_idle.eligible, "idle pool should unlock -3.8bp, got {}", q_idle.reason);

        // -4.5bp must still be rejected even with idle pool & high APR!
        let q_too_neg = score_carry_pair_with_exec_impact_and_pool(
            &cfg, "MON", AssetClass::Crypto, VenueId::PopDex, VenueId::Bulk,
            &sf, &lf, 0.99955, 0.99975, 0.99990, 1.00010, 2.0, 2.0, 5000.0, 5000.0,
            1.0, 3.2, 0.0, 3.5, 0.2, 0.2, true,
        );
        assert!(!q_too_neg.eligible && q_too_neg.reason == "basis<-4.0bp", "got {}", q_too_neg.reason);

        // Maker open-timeout cooldown helper
        let t0 = 1_700_000_000_000_000i64;
        assert!(!is_maker_skip_cooled_down(2, t0, t0 + 10_000_000, &cfg));
        assert!(is_maker_skip_cooled_down(3, t0, t0 + 10_000_000, &cfg));
        assert!(is_maker_skip_cooled_down(3, t0, t0 + 899_000_000, &cfg));
        assert!(!is_maker_skip_cooled_down(3, t0, t0 + 901_000_000, &cfg));
    }

    #[test]
    fn test_expansion_price_sanity_guard_commodity_filter_and_aliases() {
        // 1. SKHYNIX regression: Lighter Main quotes KRW (1.23M) while PopDEX & Bulk quote USD ($884 / $883).
        //    Guard MUST keep ONLY [PopDex, Bulk] and reject LighterMain!
        let skh = filter_price_compatible_venues(&[
            (VenueId::LighterMain, 1_231_123.0),
            (VenueId::PopDex, 884.1),
            (VenueId::Bulk, 883.19),
        ]);
        assert_eq!(skh, vec![VenueId::PopDex, VenueId::Bulk]);

        // 2. QCOM regression: dead zero-price book on LighterMain must drop -> <2 venues -> empty!
        let qcom = filter_price_compatible_venues(&[
            (VenueId::LighterMain, 0.0),
            (VenueId::PopDex, 162.65),
        ]);
        assert!(qcom.is_empty());

        // 3. SPCX across all 5 venues (~$153.5 including Bulk SPACEX-USD) keeps all 5!
        let spcx = filter_price_compatible_venues(&[
            (VenueId::LighterMain, 153.56),
            (VenueId::LighterRh, 153.62),
            (VenueId::Arcus, 153.53),
            (VenueId::PopDex, 153.75),
            (VenueId::Bulk, 153.5625),
        ]);
        assert_eq!(spcx.len(), 5);

        // 4. Two-venue scale mismatch (1000x off) must return empty
        let mismatch = filter_price_compatible_venues(&[
            (VenueId::LighterMain, 2406.9),
            (VenueId::Bulk, 153.56),
        ]);
        assert!(mismatch.is_empty());

        // 5. Commodities / Indices / FX excluded even without Arcus category; Crypto/Equity/24h RWA pass
        assert!(is_commodity_index_or_fx("WTI", None));
        assert!(is_commodity_index_or_fx("US500", None));
        assert!(is_commodity_index_or_fx("XAG", None));
        assert!(is_commodity_index_or_fx("SLV", Some("COMMODITIES")));
        assert!(is_commodity_index_or_fx("EURUSD", None));
        assert!(!is_commodity_index_or_fx("KIOXIA", None));
        assert!(!is_commodity_index_or_fx("MNT", None));
        assert!(!is_commodity_index_or_fx("COIN", Some("EQUITIES")));

        // 6. Verified 1:1 cross-venue aliases
        assert_eq!(bulk_canonical_symbol("SPACEX-USD"), "SPCX");
        assert_eq!(lighter_canonical_symbol("1000PEPE"), "KPEPE");
        assert_eq!(lighter_canonical_symbol("1000BONK"), "KBONK");
        assert_eq!(lighter_canonical_symbol("1000SHIB"), "KSHIB");
        assert_eq!(lighter_canonical_symbol("1000FLOKI"), "KFLOKI");
    }

    #[test]
    fn test_anti_orphaning_pin_safe_prune_and_runtime_adoption() {
        let boot = 1_700_000_000_000_000i64;
        let opened = boot - 48 * 3_600_000_000;
        let pos = CarryPosition {
            symbol: "MORPHO".into(),
            short_venue: VenueId::HlMain,
            long_venue: VenueId::LighterMain,
            qty: 80.2,
            notional_usd: 139.6,
            short_entry_px: 1.7412,
            long_entry_px: 1.7424,
            entry_basis_bps: -7.1,
            roundtrip_fee_bps: 8.6,
            opened_ts_us: opened,
            last_update_ts_us: opened,
            last_live_apr_pct: -24.0,
            last_hist24_apr_pct: -5.0,
            last_hist72_apr_pct: 0.0,
            last_exit_basis_bps: 0.0,
            est_cum_funding_usd: 0.0,
            short_move_pct: 0.0,
            min_liq_dist_pct: None,
            min_venue_free_ratio: None,
            stale_live_streak: 0,
            severe_flip_streak: 0,
            last_trade_ts_us: opened,
            position_id: String::new(),
            version: 1,
        };

        // 1. Boot pinning: adds missing active position into candidate list AND enriches partial venues
        let mut cands = vec![];
        assert_eq!(pin_active_positions_into_candidates(&mut cands, &[pos.clone()]), 1);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].symbol, "MORPHO");
        assert_eq!(cands[0].venues, vec![VenueId::HlMain, VenueId::LighterMain]);
        // Re-running is idempotent
        assert_eq!(pin_active_positions_into_candidates(&mut cands, &[pos.clone()]), 0);

        // 2. Safe prune gate:
        //    - Missing spec on one venue -> MUST NOT prune even if positions read 0.0!
        assert!(!should_prune_flat_carry_position(
            boot + 60_000_000, boot, opened, opened, true, false,
            boot + 40_000_000, boot + 40_000_000, 0.0, 0.0, 0.1
        ));
        //    - Too soon after boot (10s < 30s) -> MUST NOT prune!
        assert!(!should_prune_flat_carry_position(
            boot + 10_000_000, boot, opened, opened, true, true,
            boot + 8_000_000, boot + 8_000_000, 0.0, 0.0, 0.1
        ));
        //    - One venue hasn't completed post-boot REST sync yet (sync == 0) -> MUST NOT prune!
        assert!(!should_prune_flat_carry_position(
            boot + 60_000_000, boot, opened, opened, true, true,
            boot + 40_000_000, 0, 0.0, 0.0, 0.1
        ));
        //    - Both specs loaded, >=30s post-boot, both freshly synced post-boot, both flat -> PRUNE!
        assert!(should_prune_flat_carry_position(
            boot + 60_000_000, boot, opened, opened, true, true,
            boot + 40_000_000, boot + 45_000_000, 0.0, 0.0, 0.1
        ));

        // 3. Runtime orphan adoption:
        //    - Matched hedged pair (MORPHO: -80.2 HL / +80.2 LM @ $1.52 = $122) -> ADOPTS!
        let found = detect_orphaned_hedged_pair(
            &[(VenueId::HlMain, -80.2), (VenueId::LighterMain, 80.2)],
            1.52,
        );
        assert_eq!(found, Some((VenueId::HlMain, VenueId::LighterMain, 80.2)));
        //    - Dust (< $20) or single-leg or >5% mismatch -> NEVER adopts!
        assert!(detect_orphaned_hedged_pair(&[(VenueId::PopDex, -1.0), (VenueId::Arcus, 0.37)], 1.0).is_none());
        assert!(detect_orphaned_hedged_pair(&[(VenueId::HlMain, -5.0), (VenueId::LighterMain, 5.0)], 1.5).is_none());
        assert!(detect_orphaned_hedged_pair(&[(VenueId::LighterMain, -100.0), (VenueId::LighterRh, 100.0)], 2.0).is_none());
    }

    #[test]
    fn test_carry_maker_binance_toxic_pull_and_fast_chase() {
        // 1. Resting BUY Maker threatened by Binance drop >= 3.0bp -> instant ToxicPull (even at age=50ms and 0 remaining requotes!)
        let (act, adv) = eval_carry_maker_leader_action(Side::Buy, 100.0, 99.965, 50, 3.0, 5.0, 3);
        assert_eq!(act, LeaderMakerAction::ToxicPull);
        assert!((adv - 3.5).abs() < 0.05);

        let (act0, _) = eval_carry_maker_leader_action(Side::Buy, 100.0, 99.965, 50, 3.0, 5.0, 0);
        assert_eq!(act0, LeaderMakerAction::ToxicPull, "ToxicPull must protect capital even with 0 requote budget");

        // 2. Resting BUY Maker: Binance jumps UP +6bp (favorable)
        //    - Too young (< 2000ms) -> Hold (no churn!)
        let (act_young, _) = eval_carry_maker_leader_action(Side::Buy, 100.0, 100.06, 800, 3.0, 5.0, 3);
        assert_eq!(act_young, LeaderMakerAction::Hold);
        //    - >= 2000ms with budget -> FastChase!
        let (act_chase, adv_c) = eval_carry_maker_leader_action(Side::Buy, 100.0, 100.06, 2500, 3.0, 5.0, 3);
        assert_eq!(act_chase, LeaderMakerAction::FastChase);
        assert!((adv_c - (-6.0)).abs() < 0.05);
        //    - >= 2000ms with 0 budget -> Hold (never spam rate limits)
        let (act_nobudget, _) = eval_carry_maker_leader_action(Side::Buy, 100.0, 100.06, 2500, 3.0, 5.0, 0);
        assert_eq!(act_nobudget, LeaderMakerAction::Hold);

        // 3. Resting SELL Maker threatened by Binance spike >= 3.0bp -> instant ToxicPull!
        let (act_s, adv_s) = eval_carry_maker_leader_action(Side::Sell, 100.0, 100.035, 100, 3.0, 5.0, 5);
        assert_eq!(act_s, LeaderMakerAction::ToxicPull);
        assert!((adv_s - 3.5).abs() < 0.05);

        // 4. Resting SELL Maker: Binance drops -5.5bp favorably after 2.2s -> FastChase!
        let (act_sc, _) = eval_carry_maker_leader_action(Side::Sell, 100.0, 99.945, 2200, 3.0, 5.0, 2);
        assert_eq!(act_sc, LeaderMakerAction::FastChase);

        // 5. Small noise (+/- 2.0bp) or disabled thresholds -> Hold
        let (act_noise, _) = eval_carry_maker_leader_action(Side::Sell, 100.0, 100.02, 3000, 3.0, 5.0, 5);
        assert_eq!(act_noise, LeaderMakerAction::Hold);
        let (act_dis, _) = eval_carry_maker_leader_action(Side::Sell, 100.0, 100.10, 3000, 0.0, 0.0, 5);
        assert_eq!(act_dis, LeaderMakerAction::Hold);
    }

    #[test]
    fn topup_headroom_uses_merged_leg_but_only_charges_incremental_im() {
        // Recorded leg amounts and rounded guard readings. Reconstruct the collateral
        // consistent with a synthetic reading, not an exchange account snapshot.
        for (held, add, distance, gross, longs) in [
            (139.8, 129.6, 29.9, 429.6, 239.6), // PENGU
            (99.8, 169.8, 27.8, 289.8, 99.8),   // PUMP
        ] {
            let after = (held + add) * distance / 100.0;
            let free = after + 0.20 * add;
            // The old incremental-only gate allowed both fills.
            assert!(check_post_open_liq_headroom(
                VenueId::Backpack, 162.0, free, gross, longs, add, 30.0,
            ).is_ok());
            let cap = incremental_collateral_cap(free, 0.20, held, 0.0, 30.0);
            assert!(cap < add);
            assert!(((free - 0.20 * cap) / (held + cap) - 0.40).abs() < 1e-9);
            let scaled = max_notional_for_liq_headroom(
                VenueId::Backpack, 162.0, free, gross, longs, cap, 100.0, 30.0,
            );
            assert!(scaled == 0.0 || (scaled >= 100.0 && (free - 0.20 * scaled) / (held + scaled) >= 0.40));
        }
    }

    #[test]
    fn collateral_cap_protects_pool_neighbors_and_shared_margin() {
        let cap = incremental_collateral_cap;
        assert!((cap(120.0, 0.2, 0.0, 0.0, 30.0) - 200.0).abs() < 1e-9);
        assert!((cap(120.0, 0.2, 0.0, 275.0, 30.0) - 50.0).abs() < 1e-9);
        assert!((cap(120.0, 0.4 + 0.4, 60.0, 0.0, 30.0) - 80.0).abs() < 1e-9);
        assert_eq!(cap(40.0, 0.2, 100.0, 0.0, 30.0), 0.0);
        assert_eq!(cap(f64::NAN, 0.2, 100.0, 0.0, 30.0), 0.0);
        assert!(cap(40.0, 0.2, 100.0, 0.0, 0.0).is_infinite());
    }

    #[test]
    fn test_bulk_post_open_liq_headroom_and_per_venue_unwind_priority() {
        // 1. Reproduce exact 2026-12-23 21:07 Bulk self-destruct:
        //    Bulk eq=$547, free=$412, existing MON long=$672, trying to add ANT long=$450 (total $1122).
        //    With min_liq_distance_pct=30% (+10% buffer => 40% required), Bulk max gross = 547/0.48 = $1139.6;
        //    $672 + $450 = $1122 fits safely (proj_bulk_liq = 40.75% >= 40%), whereas adding a 3rd $450 position
        //    (cur_gross=$1122) MUST be rejected and capped to 0 (preventing opening right into liq_distance_guard!).
        assert!(check_post_open_liq_headroom(VenueId::Bulk, 547.0, 412.0, 672.0, 672.0, 450.0, 30.0).is_ok());
        assert_eq!(
            check_post_open_liq_headroom(VenueId::Bulk, 547.0, 322.0, 1122.0, 1122.0, 450.0, 30.0),
            Err("low_post_open_bulk_liq_dist")
        );
        // Under old 45% threshold (req 55%), MON $672 + ANT $450 would be blocked & auto-scaled cleanly:
        assert_eq!(
            check_post_open_liq_headroom(VenueId::Bulk, 547.0, 412.0, 672.0, 672.0, 450.0, 45.0),
            Err("low_post_open_bulk_liq_dist")
        );
        let scaled = max_notional_for_liq_headroom(VenueId::Bulk, 547.0, 412.0, 672.0, 672.0, 450.0, 60.0, 45.0);
        // 547 / 0.63 = 868.25 -> headroom 196.25 -> *0.98 floored to $10 = $190
        assert!((scaled - 190.0).abs() < 1e-6, "got scaled={}", scaled);
        assert!(check_post_open_liq_headroom(VenueId::Bulk, 547.0, 412.0, 672.0, 672.0, scaled, 45.0).is_ok());

        // 2. Per-venue liq_distance_guard unwind priority: newly opened ANT ($0 accrued, 11s old, +45% APR)
        //    MUST be unwound BEFORE winning high-APR MON (+$0.83 accrued, 4h old, +85% APR, +15.6% long gain)!
        let now = 1_798_031_267_000_000i64;
        let mon = CarryPosition {
            symbol: "MON".into(),
            short_venue: VenueId::LighterMain,
            long_venue: VenueId::Bulk,
            qty: 78315.0,
            notional_usd: 672.0,
            short_entry_px: 0.0074,
            long_entry_px: 0.0074,
            entry_basis_bps: -3.0,
            roundtrip_fee_bps: 5.6,
            opened_ts_us: now - 4 * 3600 * 1_000_000,
            last_update_ts_us: now,
            last_live_apr_pct: 85.0,
            last_hist24_apr_pct: 62.0,
            last_hist72_apr_pct: 60.0,
            last_exit_basis_bps: 0.0,
            est_cum_funding_usd: 0.834,
            short_move_pct: 15.9,
            min_liq_dist_pct: Some(28.0),
            min_venue_free_ratio: Some(0.53),
            stale_live_streak: 0,
            severe_flip_streak: 0,
            last_trade_ts_us: now - 4 * 3600 * 1_000_000,
            position_id: String::new(),
            version: 1,
        };
        let ant = CarryPosition {
            symbol: "ANT".into(),
            short_venue: VenueId::PopDex,
            long_venue: VenueId::Bulk,
            qty: 3.19,
            notional_usd: 450.0,
            short_entry_px: 141.18,
            long_entry_px: 140.97,
            entry_basis_bps: 5.75,
            roundtrip_fee_bps: 6.4,
            opened_ts_us: now - 11 * 1_000_000,
            last_update_ts_us: now,
            last_live_apr_pct: 44.9,
            last_hist24_apr_pct: 15.7,
            last_hist72_apr_pct: 15.7,
            last_exit_basis_bps: 0.0,
            est_cum_funding_usd: 0.0,
            short_move_pct: 0.0,
            min_liq_dist_pct: Some(28.0),
            min_venue_free_ratio: Some(0.57),
            stale_live_streak: 0,
            severe_flip_streak: 0,
            last_trade_ts_us: now - 11 * 1_000_000,
            position_id: String::new(),
            version: 1,
        };
        let mut cfg = test_cfg();
        cfg.min_liq_distance_pct = 30.0;
        let (dec_mon, snap_mon) = evaluate_single_leg_safety_with_collateral(
            &cfg, &mon, Some(0.00858), Some(0.00856), Some(0.02), Some(0.00616), Some(0.55), Some(0.53), Some(500.0), Some(300.0),
        );
        let (dec_ant, snap_ant) = evaluate_single_leg_safety_with_collateral(
            &cfg, &ant, Some(141.18), Some(140.97), Some(300.0), Some(101.50), Some(0.91), Some(0.57), Some(800.0), Some(300.0),
        );
        assert_eq!(dec_mon, ExitDecision::Exit("liq_distance_guard"));
        assert_eq!(dec_ant, ExitDecision::Exit("liq_distance_guard"));
        assert_eq!(snap_mon.liq_distressed_venue, Some(VenueId::Bulk));
        assert_eq!(snap_ant.liq_distressed_venue, Some(VenueId::Bulk));
        let prio_mon = liq_unwind_priority_score(&mon, &snap_mon, VenueId::Bulk, now);
        let prio_ant = liq_unwind_priority_score(&ant, &snap_ant, VenueId::Bulk, now);
        assert!(prio_ant > prio_mon + 50.0, "ANT ({:.1}) must unwind before MON ({:.1})", prio_ant, prio_mon);
    }

    #[test]
    fn test_open_dust_partial_fill_grace_vs_zero_wait_close() {
        // Brand-new open: $24 fill on $450 order (min_hedge=$12.5, open_dust_floor=$60)
        // keeps resting briefly (<2000ms), then hedges immediately at >=2000ms or once >=$60!
        assert!(should_keep_resting_partial_with_open_grace(130.0, 2414.0, 24.3, 12.5, 60.0, 300));
        assert!(!should_keep_resting_partial_with_open_grace(130.0, 2414.0, 24.3, 12.5, 60.0, 2000));
        assert!(!should_keep_resting_partial_with_open_grace(400.0, 2414.0, 74.6, 12.5, 60.0, 100));
        // Close leg (open_dust_floor == 0.0): strictly 0ms immediate hedge on any fill >= min_hedge ($12.5)!
        assert!(!should_keep_resting_partial_with_open_grace(130.0, 2414.0, 24.3, 12.5, 0.0, 0));
        // Tiny sub-min_hedge sliver (<$12.5) still waits on both open and close:
        assert!(should_keep_resting_partial_with_open_grace(30.0, 2414.0, 5.6, 12.5, 0.0, 5000));
        // Regression test: Bulk min_notional=$50 -> min_hedge=$62.5 > $60 cap MUST NEVER panic!
        assert!((calc_open_dust_floor_usd(false, 450.0, 62.5) - 62.5).abs() < 1e-6);
        assert!((calc_open_dust_floor_usd(false, 450.0, 12.5) - 60.0).abs() < 1e-6);
        assert!((calc_open_dust_floor_usd(false, 200.0, 12.5) - 30.0).abs() < 1e-6);
        assert_eq!(calc_open_dust_floor_usd(true, 450.0, 62.5), 0.0);
    }

    #[test]
    fn test_safety_exit_merges_liq_and_margin_guards_per_pool_no_double_kill() {
        // Reproduces 2026-12-23 23:21 CST Lighter-RH double-kill:
        // AAVE triggered liq_distance_guard (24.2%) while CASHCAT triggered low_venue_margin_guard (17.4%)
        // on the EXACT same Lighter-RH pool. Merging with shared relieved_pools MUST unwind ONLY AAVE!
        let now = now_us();
        let aave = CarryPosition {
            symbol: "AAVE".into(),
            short_venue: VenueId::Arcus,
            long_venue: VenueId::LighterRh,
            qty: 5.045,
            notional_usd: 448.0,
            short_entry_px: 89.0,
            long_entry_px: 89.0,
            entry_basis_bps: 1.4,
            roundtrip_fee_bps: 3.0,
            opened_ts_us: now - 3600 * 1_000_000,
            last_update_ts_us: now,
            last_live_apr_pct: 25.0,
            last_hist24_apr_pct: 25.0,
            last_hist72_apr_pct: 25.0,
            last_exit_basis_bps: 0.0,
            est_cum_funding_usd: 1.29,
            short_move_pct: -0.5,
            min_liq_dist_pct: Some(24.2),
            min_venue_free_ratio: Some(0.174),
            stale_live_streak: 0,
            severe_flip_streak: 0,
            last_trade_ts_us: now - 3600 * 1_000_000,
            position_id: String::new(),
            version: 1,
        };
        let cashcat = CarryPosition {
            symbol: "CASHCAT".into(),
            short_venue: VenueId::Arcus,
            long_venue: VenueId::LighterRh,
            qty: 6378.4,
            notional_usd: 280.5,
            short_entry_px: 0.04396,
            long_entry_px: 0.04400,
            entry_basis_bps: -9.09,
            roundtrip_fee_bps: 3.0,
            opened_ts_us: now - 14 * 1_000_000,
            last_update_ts_us: now,
            last_live_apr_pct: 93.9,
            last_hist24_apr_pct: 32.3,
            last_hist72_apr_pct: 32.3,
            last_exit_basis_bps: 0.0,
            est_cum_funding_usd: 0.0,
            short_move_pct: 0.1,
            min_liq_dist_pct: Some(38.9),
            min_venue_free_ratio: Some(0.174),
            stale_live_streak: 0,
            severe_flip_streak: 0,
            last_trade_ts_us: now - 14 * 1_000_000,
            position_id: String::new(),
            version: 1,
        };
        let snap_aave = SingleLegSafetySnapshot {
            short_move_pct: -0.5,
            long_move_pct: -0.4,
            min_liq_dist_pct: Some(24.2),
            min_venue_free_ratio: Some(0.174),
            distressed_venue: Some(VenueId::LighterRh),
            liq_distressed_venue: Some(VenueId::LighterRh),
        };
        let snap_cat = SingleLegSafetySnapshot {
            short_move_pct: 0.1,
            long_move_pct: -0.2,
            min_liq_dist_pct: Some(38.9),
            min_venue_free_ratio: Some(0.174),
            distressed_venue: Some(VenueId::LighterRh),
            liq_distressed_venue: None,
        };

        let mut immediate_exits = Vec::new();
        let mut liq_distressed = HashMap::new();
        liq_distressed.insert(VenueId::LighterRh, (10.0, aave, snap_aave));
        let mut margin_distressed = HashMap::new();
        margin_distressed.insert(VenueId::LighterRh, (-40.0, cashcat, snap_cat));

        merge_throttled_pool_safety_exits(&mut immediate_exits, liq_distressed, margin_distressed);
        assert_eq!(
            immediate_exits.len(),
            1,
            "MUST unwind at most 1 position per distressed pool per cycle!"
        );
        assert_eq!(immediate_exits[0].0.symbol, "AAVE");
        assert_eq!(immediate_exits[0].1, "liq_distance_guard");
    }

    #[test]
    fn test_low_apr_take_profit_harvest_and_guards() {
        let cfg = test_cfg();
        // Use an exact hour boundary (499_390 * 3600s) so :15 and :55 offsets are exact
        let opened: i64 = 1_797_804_000_000_000;
        assert_eq!((opened / 1_000_000) % 3600, 0);
        let t_4h30 = opened + 4 * 3_600_000_000 + 30 * 60 * 1_000_000;
        let t_3h = opened + 3 * 3_600_000_000 + 15 * 60 * 1_000_000;
        let t_66h = opened + 66 * 3_600_000_000 + 15 * 60 * 1_000_000;
        let t_66h_55m = opened + 66 * 3_600_000_000 + 55 * 60 * 1_000_000;

        // 1. ONDO-like Path 2 harvest: held 66h, live 0.0%, lagging hist24 28.9%, entry -11.1bp,
        //    exit +22.4bp (gross MTM +11.3bp > 0, net basis +1.9bp, funding +24.8bp => total +26.7bp >= +8bp)
        let mut ondo = CarryPosition {
            symbol: "ONDO".into(),
            short_venue: VenueId::PopDex,
            long_venue: VenueId::HlMain,
            qty: 2426.0,
            notional_usd: 460.0,
            short_entry_px: 0.1896,
            long_entry_px: 0.18961,
            entry_basis_bps: -11.1,
            roundtrip_fee_bps: 9.4,
            opened_ts_us: opened,
            last_update_ts_us: t_66h,
            last_live_apr_pct: 0.0,
            last_hist24_apr_pct: 28.9,
            last_hist72_apr_pct: 45.5,
            last_exit_basis_bps: 22.4,
            est_cum_funding_usd: 1.14, // +24.8bp
            short_move_pct: -17.0,
            min_liq_dist_pct: Some(194.0),
            min_venue_free_ratio: Some(0.41),
            stale_live_streak: 5,
            severe_flip_streak: 0,
            last_trade_ts_us: opened,
            position_id: String::new(),
            version: 1,
        };
        // Streak 5 (< 6 = 30m) -> HOLD (anti-whipsaw)
        assert_eq!(
            evaluate_carry_exit(&cfg, &ondo, t_66h, 0.0, 28.9, 22.4, None, false),
            ExitDecision::Hold
        );
        // Streak 6 (>= 30m) -> EXIT `low_apr_take_profit` even though hist24 is still 28.9%!
        ondo.stale_live_streak = 6;
        assert_eq!(
            evaluate_carry_exit(&cfg, &ondo, t_66h, 0.0, 28.9, 22.4, None, false),
            ExitDecision::Exit("low_apr_take_profit")
        );
        // Still respects top-of-hour funding harvest lock at :55 when live > 0%, but fires when live <= 0%
        assert_eq!(
            evaluate_carry_exit(&cfg, &ondo, t_66h_55m, 0.5, 28.9, 22.4, None, false),
            ExitDecision::Hold
        );
        assert_eq!(
            evaluate_carry_exit(&cfg, &ondo, t_66h_55m, 0.0, 28.9, 22.4, None, false),
            ExitDecision::Exit("low_apr_take_profit")
        );
        // If live APR recovers (>= 3%), holds!
        assert_eq!(
            evaluate_carry_exit(&cfg, &ondo, t_66h, 12.0, 28.9, 22.4, None, false),
            ExitDecision::Hold
        );

        // 2. MNT-like Path 1 net-basis lock: held 4.5h (>= 4h), live -0.4%, hist24 30.4%,
        //    entry +15.0bp, fee 8.6bp, exit -1.0bp (>= -2bp) => net_basis +5.4bp >= +4bp
        let mut mnt = ondo.clone();
        mnt.symbol = "MNT".into();
        mnt.notional_usd = 100.0;
        mnt.entry_basis_bps = 15.0;
        mnt.roundtrip_fee_bps = 8.6;
        mnt.est_cum_funding_usd = 0.027; // +2.7bp
        mnt.stale_live_streak = 12;
        // Too early (3h < 4h) -> HOLD
        assert_eq!(
            evaluate_carry_exit(&cfg, &mnt, t_3h, -0.4, 30.4, -1.0, None, false),
            ExitDecision::Hold
        );
        // At 4.5h with clean exit basis (-1.0bp >= -2.0bp) -> EXIT `low_apr_take_profit`
        assert_eq!(
            evaluate_carry_exit(&cfg, &mnt, t_4h30, -0.4, 30.4, -1.0, None, false),
            ExitDecision::Exit("low_apr_take_profit")
        );
        // Hostile exit basis (-6.3bp < -2.0bp) -> HOLD (never dump into wide exit spread!)
        assert_eq!(
            evaluate_carry_exit(&cfg, &mnt, t_4h30, -0.4, 30.4, -6.3, None, false),
            ExitDecision::Hold
        );

        // 3. USELESS-like trap: positive gross MTM (+0.2bp) ONLY from entry (+11.7bp),
        //    but hostile exit basis (-11.5bp) and net basis (-11.8bp) -> MUST HOLD!
        let mut useless = ondo.clone();
        useless.symbol = "USELESS".into();
        useless.notional_usd = 450.0;
        useless.entry_basis_bps = 11.7;
        useless.roundtrip_fee_bps = 12.0;
        useless.est_cum_funding_usd = 0.55; // +12.2bp => total +0.4bp
        useless.stale_live_streak = 11;
        assert_eq!(
            evaluate_carry_exit(&cfg, &useless, t_66h, 0.0, 15.0, -11.5, None, false),
            ExitDecision::Hold
        );

        // 4. ALGO-like negative MTM (-3.3bp) and net loss (-5.5bp) -> MUST HOLD!
        let mut algo = ondo.clone();
        algo.symbol = "ALGO".into();
        algo.notional_usd = 380.0;
        algo.entry_basis_bps = 0.0;
        algo.roundtrip_fee_bps = 8.6;
        algo.est_cum_funding_usd = 0.24; // +6.3bp
        algo.stale_live_streak = 55;
        assert_eq!(
            evaluate_carry_exit(&cfg, &algo, t_66h, 0.4, 16.7, -3.3, None, false),
            ExitDecision::Hold
        );

        // 5. Execution safety: patient Maker only (never emergency, never Taker fallback),
        //    and `soft_close_min_basis_bps` protects ONDO (+8.6bp floor) & MNT (-2.5bp floor, 0.0bp target)
        assert!(!is_emergency_exit_reason("low_apr_take_profit"));
        assert!(!allow_taker_fallback_on_close("low_apr_take_profit", true));
        let ondo_floor = soft_close_min_basis_bps(&cfg, &ondo, "low_apr_take_profit", 66.0, 24.8);
        assert!(
            (ondo_floor - 8.6).abs() < 1e-6,
            "expected ONDO floor +8.6bp (protects positive MTM), got {ondo_floor}"
        );
        let mnt_floor = soft_close_min_basis_bps(&cfg, &mnt, "low_apr_take_profit", 4.5, 2.7);
        assert!(
            (mnt_floor - (-2.5)).abs() < 1e-6,
            "expected MNT floor -2.5bp (targets 0.0bp), got {mnt_floor}"
        );
        assert!((soft_close_target_basis_bps(mnt_floor) - 0.0).abs() < 1e-6);

        // 6. Can be cleanly disabled by setting `low_apr_tp_min_streak = 0`
        let mut disabled_cfg = cfg.clone();
        disabled_cfg.low_apr_tp_min_streak = 0;
        assert_eq!(
            evaluate_carry_exit(&disabled_cfg, &ondo, t_66h, 0.0, 28.9, 22.4, None, false),
            ExitDecision::Hold
        );
    }

    #[test]
    fn test_cancel_race_risk_delta_recovery_and_naked_single_leg_detector() {
        // 1. CC exact regression: hl-main ALO Sell 3780 filled during ToxicPull cancel flight
        //    (engine.rs recorded WS fill in RiskManager after attempt_start_us) -> MUST recover 3780.0!
        let attempt_start = 1_798_050_000_000_000i64;
        assert_eq!(
            detect_missed_maker_fill_from_risk_delta(
                0.0,
                -3780.0,
                attempt_start + 12_000_000,
                attempt_start,
                Side::Sell,
                3780.0,
                1.0,
            ),
            Some(3780.0)
        );
        // Partial cancel-race fill on Buy side -> recovers exact delta
        assert_eq!(
            detect_missed_maker_fill_from_risk_delta(
                100.0,
                250.0,
                attempt_start + 5_000_000,
                attempt_start,
                Side::Buy,
                500.0,
                1.0,
            ),
            Some(150.0)
        );
        // Stale last_fill_ts (< attempt_start_us, e.g. 15s REST reconcile drift) -> MUST return None!
        assert_eq!(
            detect_missed_maker_fill_from_risk_delta(
                0.0,
                -3780.0,
                attempt_start - 1_000_000,
                attempt_start,
                Side::Sell,
                3780.0,
                1.0,
            ),
            None
        );
        // Opposite-side change or sub-min_base dust -> None
        assert_eq!(
            detect_missed_maker_fill_from_risk_delta(
                0.0,
                3780.0,
                attempt_start + 1_000_000,
                attempt_start,
                Side::Sell,
                3780.0,
                1.0,
            ),
            None
        );
        assert_eq!(
            detect_missed_maker_fill_from_risk_delta(
                0.0,
                -0.2,
                attempt_start + 1_000_000,
                attempt_start,
                Side::Sell,
                3780.0,
                1.0,
            ),
            None
        );

        // 2. Untracked naked single-leg detector:
        //    CC naked short -3780 @ $0.079 (~$298.6 >= $15) on HlMain alone -> detected!
        assert_eq!(
            detect_untracked_naked_single_leg(&[(VenueId::HlMain, -3780.0)], 0.079, 15.0),
            Some((VenueId::HlMain, -3780.0))
        );
        // Even with tiny sub-$5 dust on another venue ($0.079 < $5), still detects the real naked leg!
        assert_eq!(
            detect_untracked_naked_single_leg(
                &[(VenueId::HlMain, -3780.0), (VenueId::LighterMain, 1.0)],
                0.079,
                15.0,
            ),
            Some((VenueId::HlMain, -3780.0))
        );
        // Hedged two-leg pair (orphan pair) -> MUST return None (left to detect_orphaned_hedged_pair!)
        assert_eq!(
            detect_untracked_naked_single_leg(
                &[(VenueId::HlMain, -3780.0), (VenueId::LighterMain, 3780.0)],
                0.079,
                15.0,
            ),
            None
        );
        // Any second venue with >= $5 position -> MUST return None
        assert_eq!(
            detect_untracked_naked_single_leg(
                &[(VenueId::HlMain, -3780.0), (VenueId::LighterMain, 100.0)],
                0.079,
                15.0,
            ),
            None
        );
        // Single-leg dust < $15 (e.g. ZEC / WLD / WLFI) -> MUST return None
        assert_eq!(
            detect_untracked_naked_single_leg(&[(VenueId::Arcus, 0.7)], 0.14, 15.0),
            None
        );
    }

    #[test]
    fn test_p0_zombie_entry_credit_dust_stub_thin_tp_and_hist72_upgrades() {
        let mut cfg = test_cfg();
        cfg.min_hold_hours = 16.0;
        cfg.min_scaled_notional_usd = 100.0;
        cfg.min_hist72_apr_pct = 10.0;
        cfg.max_payback_hours = 24.0;
        let opened: i64 = 1_797_804_000_000_000;

        // 1. ZRO live regression: entered at +15.3bp structural basis, stuck 207h at 0% live / 0% h24
        //    with single-leg exit_basis = -24.7bp. Must unlock both evaluate_carry_exit & soft_close_min_basis_bps!
        let zro_stuck = CarryPosition {
            symbol: "ZRO".into(),
            short_venue: VenueId::HlMain,
            long_venue: VenueId::PopDex,
            qty: 304.4,
            notional_usd: 220.0,
            short_entry_px: 0.72323,
            long_entry_px: 0.7228,
            entry_basis_bps: 15.3,
            roundtrip_fee_bps: 9.4,
            opened_ts_us: opened,
            last_update_ts_us: opened,
            last_live_apr_pct: 0.0,
            last_hist24_apr_pct: 0.0,
            last_hist72_apr_pct: 0.0,
            last_exit_basis_bps: -24.7,
            est_cum_funding_usd: 0.02,
            short_move_pct: -22.0,
            min_liq_dist_pct: Some(340.0),
            min_venue_free_ratio: Some(0.31),
            stale_live_streak: 90,
            severe_flip_streak: 0,
            last_trade_ts_us: opened,
            position_id: String::new(),
            version: 1,
        };
        let t_207h = opened + 207 * 3_600_000_000 + 15 * 60 * 1_000_000;
        assert_eq!(
            evaluate_carry_exit(&cfg, &zro_stuck, t_207h, 0.0, 0.0, -24.7, None, true),
            ExitDecision::Exit("apr_decay")
        );
        let zro_floor = soft_close_min_basis_bps(&cfg, &zro_stuck, "apr_decay", 207.0, 0.9);
        assert!(
            zro_floor <= -25.0,
            "expected ZRO 207h structural+stale floor <= -25bp, got {zro_floor}"
        );

        // 2. CRWV tiny dust stub regression: $28 notional held 254h with 1.4% live APR -> dust_stub_cleanup!
        let mut crwv = zro_stuck.clone();
        crwv.symbol = "CRWV".into();
        crwv.notional_usd = 28.0;
        crwv.entry_basis_bps = 7.4;
        crwv.last_live_apr_pct = 1.4;
        crwv.last_hist24_apr_pct = 38.0;
        crwv.est_cum_funding_usd = 0.04;
        assert_eq!(
            evaluate_carry_exit(&cfg, &crwv, t_207h, 1.4, 38.0, -11.1, None, true),
            ExitDecision::Exit("dust_stub_cleanup")
        );
        assert!(!is_emergency_exit_reason("dust_stub_cleanup"));
        assert!(!allow_taker_fallback_on_close("dust_stub_cleanup", true));

        // 3. KIOXIA profit-aware thin-book gate: +25.7bp net basis TP with 5.9bp L2 impact MUST NOT defer,
        //    while ordinary apr_decay at 30h STILL defers on 5.9bp impact!
        assert!(!should_defer_soft_close_thin_book_with_edge(
            "basis_take_profit",
            5.9,
            25.7,
            15.0,
            133.0
        ));
        assert!(should_defer_soft_close_thin_book_with_edge(
            "basis_take_profit",
            14.5,
            25.7,
            15.0,
            133.0
        ));
        assert!(should_defer_soft_close_thin_book_with_edge(
            "apr_decay",
            5.9,
            -2.0,
            15.0,
            30.0
        ));
        assert!(!should_defer_soft_close_thin_book_with_edge(
            "apr_decay",
            5.9,
            -2.0,
            15.0,
            120.0
        ));

        // 4. Smart rotation with sustained 60m live collapse bypasses lagging 24h avg (TRUMP / LIT / SEI regression)
        let mut trump = zro_stuck.clone();
        trump.symbol = "TRUMP".into();
        trump.notional_usd = 459.5;
        trump.entry_basis_bps = -18.7;
        trump.last_live_apr_pct = 0.0;
        trump.last_hist24_apr_pct = 13.9;
        trump.est_cum_funding_usd = 3.06; // +66.6bp accrued funding
        trump.stale_live_streak = 23;
        let strong_alt = CarryCandidateQuote {
            symbol: "SKHYNIX".into(),
            asset_class: AssetClass::Crypto,
            short_venue: VenueId::PopDex,
            long_venue: VenueId::Bulk,
            maker_leg: Some(VenueId::Bulk),
            target_notional_usd: 450.0,
            live_apr_pct: 120.0,
            hist24_apr_pct: 35.0,
            hist72_apr_pct: 25.0,
            hist_apr_pct: 31.5,
            composite_apr_pct: 75.0,
            score_apr_pct: 78.0,
            entry_basis_bps: 9.0,
            max_adverse_basis_bps: 0.0,
            roundtrip_fee_bps: 6.4,
            payback_hours: 0.0,
            short_spread_bps: 2.0,
            long_spread_bps: 1.0,
            short_bid_depth_usd: 20_000.0,
            long_ask_depth_usd: 10_000.0,
            min_vol_usd: Some(500_000.0),
            eligible: true,
            reason: "ok".into(),
        };
        let t_20h = opened + 20 * 3_600_000_000 + 15 * 60 * 1_000_000;
        assert_eq!(
            evaluate_carry_exit(&cfg, &trump, t_20h, 0.0, 13.9, 12.1, Some(&strong_alt), true),
            ExitDecision::Exit("smart_rotation")
        );

        // 5. 1-day spike filter (`min_hist72_apr_pct = 10%`): blocks AAVE-like h24=+49%, h72=+7% spike,
        //    while allowing durable h72=+25% spreads!
        let spike_s = VenueFundingData {
            live_apr_pct: 60.0,
            avg24_apr_pct: 49.0,
            avg72_apr_pct: 7.0,
            vol_24h_usd: Some(1_000_000.0),
            has_hist: true,
        };
        let flat_l = VenueFundingData {
            live_apr_pct: 0.0,
            avg24_apr_pct: 0.0,
            avg72_apr_pct: 0.0,
            vol_24h_usd: Some(1_000_000.0),
            has_hist: true,
        };
        let q_spike72 = score_carry_pair_with_exec_impact_and_pool(
            &cfg,
            "AAVE",
            AssetClass::Crypto,
            VenueId::LighterMain,
            VenueId::PopDex,
            &spike_s,
            &flat_l,
            100.02,
            100.03,
            99.99,
            100.00,
            2.0,
            2.0,
            5000.0,
            5000.0,
            0.4,
            2.8,
            1.0,
            3.2,
            0.0,
            0.0,
            false,
        );
        assert!(!q_spike72.eligible);
        assert!(q_spike72.reason.contains("hist72"), "got {}", q_spike72.reason);

        // 6. Slow-hedge latency penalty keeps Arcus (766ms) as passive Maker over HlMain (even with same fees!)
        assert_eq!(
            choose_maker_leg_with_impact(
                VenueId::HlMain,
                VenueId::Arcus,
                1.5,
                4.5,
                1.5,
                4.5,
                2.0,
                2.0,
                0.0,
                0.0,
            ),
            Some(false)
        );
    }

    /// §08 Case 7: Emergency protection during a 55-second resting Maker order.
    /// Proves:
    /// 1) Independent detection runs lock-free in << 20s while routine Maker holds `action`.
    /// 2) Preemption cancels the resting Maker order, waits for cancel confirmation & late-fill
    ///    hedging (never interrupts mid-two-leg!), then releases `action`.
    /// 3) Emergency close executes strictly sequentially (zero concurrency) on the REAL remaining qty!
    #[tokio::test]
    async fn test_07_55s_maker_wait_emergency_preempt_and_independent_detection() {
        use arb_core::{AccountSnapshot, BasisMode, RiskConfig, VenuePosition};
        use arb_venues::{async_trait, ModifyOrderReq, SubmitOutcome, TakerOutcome};
        use parking_lot::RwLock;
        use std::sync::atomic::AtomicUsize;

        struct MockAdapter {
            vid: VenueId,
            maker_ok: bool,
            place_calls: Arc<AtomicUsize>,
            cancel_calls: Arc<AtomicUsize>,
            taker_qtys: Arc<Mutex<Vec<f64>>>,
            active_execs: Arc<AtomicUsize>,
            max_concurrent_execs: Arc<AtomicUsize>,
            risk: Arc<Mutex<RiskManager>>,
            cancel_race_fill_qty: f64,
            engine_hook: Arc<Mutex<Option<Arc<FundingCarryEngine>>>>,
        }

        #[async_trait]
        impl ExchangeAdapter for MockAdapter {
            fn venue_id(&self) -> VenueId {
                self.vid
            }
            fn supports_maker(&self) -> bool {
                self.maker_ok
            }
            fn is_ready_to_trade(&self) -> bool {
                true
            }
            async fn place_maker_alo(&self, req: MakerOrderReq) -> SubmitOutcome {
                self.place_calls.fetch_add(1, Ordering::SeqCst);
                SubmitOutcome {
                    status: OrderStatus::Open,
                    order_id: Some(format!("oid-{}", req.client_order_id)),
                    client_order_id: req.client_order_id,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: false,
                    err: None,
                    rtt_us: 1000,
                }
            }
            async fn modify_maker(&self, req: ModifyOrderReq) -> SubmitOutcome {
                SubmitOutcome {
                    status: OrderStatus::Open,
                    order_id: Some(req.order_id),
                    client_order_id: req.new_client_order_id,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: false,
                    err: None,
                    rtt_us: 1000,
                }
            }
            async fn cancel_order(
                &self,
                symbol: &str,
                order_id: &str,
                client_order_id: &str,
            ) -> Result<(), String> {
                self.cancel_calls.fetch_add(1, Ordering::SeqCst);
                if self.cancel_race_fill_qty > 0.0 {
                    let q = self.cancel_race_fill_qty;
                    self.risk.lock().apply_fill(self.vid, symbol, Side::Buy, q);
                    if let Some(eng) = self.engine_hook.lock().clone() {
                        eng.on_fill(&FillEvent {
                            venue: self.vid,
                            symbol: symbol.to_string(),
                            order_id: order_id.to_string(),
                            client_order_id: client_order_id.to_string(),
                            trade_id: format!("race-fill-{}", client_order_id),
                            side: Side::Buy,
                            qty_delta: q,
                            price: 80.0,
                            fee_usd: 0.0,
                            is_maker: true,
                            exchange_ts_us: now_us(),
                            recv_ts_us: now_us(),
                        });
                    }
                }
                Ok(())
            }
            async fn cancel_all(&self, _symbol: Option<&str>) -> Result<(), String> {
                Ok(())
            }
            async fn send_taker_ioc(&self, req: TakerOrderReq) -> TakerOutcome {
                let cur = self.active_execs.fetch_add(1, Ordering::SeqCst) + 1;
                self.max_concurrent_execs.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(10)).await;
                self.taker_qtys.lock().push(req.qty);
                if !is_lighter_venue(self.vid) {
                    self.risk.lock().apply_fill(self.vid, &req.symbol, req.side, req.qty);
                }
                self.active_execs.fetch_sub(1, Ordering::SeqCst);
                let ts = now_us();
                TakerOutcome {
                    status: OrderStatus::Filled,
                    order_id: Some(format!("tk-{}", req.client_order_id)),
                    filled_qty: req.qty,
                    avg_px: Some(req.limit_px),
                    rate_limited: false,
                    margin_rejected: false,
                    unresolved: false,
                    err: None,
                    send_ts_us: ts,
                    ack_ts_us: ts,
                    fill_ts_us: ts,
                }
            }
            async fn fetch_account_snapshot(&self) -> anyhow::Result<AccountSnapshot> {
                Ok(AccountSnapshot::default())
            }
        }

        async fn run_case(cancel_race_fill_qty: f64, expected_emergency_qty: f64) {
            let tmp_dir = std::env::temp_dir().join(format!(
                "arb_test_07_{}_{}",
                std::process::id(),
                (cancel_race_fill_qty * 10.0) as u64
            ));
            let _ = std::fs::remove_dir_all(&tmp_dir);
            let _ = std::fs::create_dir_all(&tmp_dir);

            let mut cfg = test_cfg();
            cfg.maker_exec_enabled = true;
            cfg.maker_wait_secs = 55;
            cfg.maker_requote_interval_secs = 10;
            cfg.maker_fallback_to_taker_on_close = false;
            cfg.max_adverse_move_pct = 45.0;
            cfg.basis.mode = BasisMode::Observe;

            let books: SharedBooks = Arc::new(RwLock::new(HashMap::new()));
            let specs: SharedSpecs = Arc::new(RwLock::new(HashMap::new()));
            for (v, mfee, tfee) in [
                (VenueId::HlMain, 1.5, 4.5),
                (VenueId::LighterMain, 0.0, 0.0),
            ] {
                let mut ob = OrderBook::new();
                ob.apply_snapshot(vec![(49.99, 100.0)], vec![(50.01, 100.0)], 1);
                books.write().insert((v, "KIOXIA".into()), ob);
                specs.write().insert(
                    (v, "KIOXIA".into()),
                    InstrumentSpec {
                        venue: v,
                        symbol: "KIOXIA".into(),
                        venue_symbol: "KIOXIA".into(),
                        market_id: 1,
                        price_decimals: 2,
                        size_decimals: 2,
                        tick_size: 0.01,
                        step_size: 0.1,
                        min_base: 0.1,
                        min_notional: 5.0,
                        maker_fee_bps: mfee,
                        taker_fee_bps: tfee,
                        max_leverage: 5.0,
                        use_hl_sigfig: false,
                        tick_tiers: Vec::new(),
                    },
                );
            }

            let rcfg = toml::from_str::<RiskConfig>("min_free_margin_ratio = 0.25").unwrap();
            let mut rm = RiskManager::new(rcfg, vec![]);
            let now = now_us();
            rm.adopt_snapshot(
                &AccountSnapshot {
                    venue: Some(VenueId::HlMain),
                    equity_usd: 2000.0,
                    free_collateral_usd: 1500.0,
                    margin_used_usd: 500.0,
                    positions: vec![VenuePosition {
                        symbol: "KIOXIA".into(),
                        size: -10.0,
                        entry_px: Some(50.0),
                        unrealized_pnl: Some(0.0),
                        liq_px: Some(200.0),
                    }],
                    ts_us: now,
                },
                5,
                &["KIOXIA".into()],
            );
            rm.adopt_snapshot(
                &AccountSnapshot {
                    venue: Some(VenueId::LighterMain),
                    equity_usd: 2000.0,
                    free_collateral_usd: 1500.0,
                    margin_used_usd: 500.0,
                    positions: vec![VenuePosition {
                        symbol: "KIOXIA".into(),
                        size: 10.0,
                        entry_px: Some(50.0),
                        unrealized_pnl: Some(0.0),
                        liq_px: Some(10.0),
                    }],
                    ts_us: now,
                },
                5,
                &["KIOXIA".into()],
            );
            let risk = Arc::new(Mutex::new(rm));
            let (_stx, srx) = watch::channel(false);
            let telemetry = Telemetry::start(tmp_dir.to_str().unwrap(), "", false, srx);

            let place_calls = Arc::new(AtomicUsize::new(0));
            let cancel_calls = Arc::new(AtomicUsize::new(0));
            let hl_taker_qtys = Arc::new(Mutex::new(Vec::new()));
            let lm_taker_qtys = Arc::new(Mutex::new(Vec::new()));
            let active_execs = Arc::new(AtomicUsize::new(0));
            let max_concurrent_execs = Arc::new(AtomicUsize::new(0));
            let engine_hook: Arc<Mutex<Option<Arc<FundingCarryEngine>>>> = Arc::new(Mutex::new(None));

            let mut adapters: HashMap<VenueId, Arc<dyn ExchangeAdapter>> = HashMap::new();
            adapters.insert(
                VenueId::HlMain,
                Arc::new(MockAdapter {
                    vid: VenueId::HlMain,
                    maker_ok: true,
                    place_calls: Arc::clone(&place_calls),
                    cancel_calls: Arc::clone(&cancel_calls),
                    taker_qtys: Arc::clone(&hl_taker_qtys),
                    active_execs: Arc::clone(&active_execs),
                    max_concurrent_execs: Arc::clone(&max_concurrent_execs),
                    risk: Arc::clone(&risk),
                    cancel_race_fill_qty,
                    engine_hook: Arc::clone(&engine_hook),
                }),
            );
            adapters.insert(
                VenueId::LighterMain,
                Arc::new(MockAdapter {
                    vid: VenueId::LighterMain,
                    maker_ok: false,
                    place_calls: Arc::new(AtomicUsize::new(0)),
                    cancel_calls: Arc::new(AtomicUsize::new(0)),
                    taker_qtys: Arc::clone(&lm_taker_qtys),
                    active_execs: Arc::clone(&active_execs),
                    max_concurrent_execs: Arc::clone(&max_concurrent_execs),
                    risk: Arc::clone(&risk),
                    cancel_race_fill_qty: 0.0,
                    engine_hook: Arc::new(Mutex::new(None)),
                }),
            );

            let engine = FundingCarryEngine::new(
                cfg,
                20_000,
                false,
                tmp_dir.to_str().unwrap(),
                HashSet::new(),
                HashSet::new(),
                HashMap::new(),
                Arc::clone(&books),
                Arc::clone(&specs),
                adapters,
                Arc::clone(&risk),
                telemetry,
            );
            *engine_hook.lock() = Some(Arc::clone(&engine));

            let pos = CarryPosition {
                symbol: "KIOXIA".into(),
                short_venue: VenueId::HlMain,
                long_venue: VenueId::LighterMain,
                qty: 10.0,
                notional_usd: 500.0,
                short_entry_px: 50.0,
                long_entry_px: 50.0,
                entry_basis_bps: 30.0,
                roundtrip_fee_bps: 3.0,
                opened_ts_us: now - 3600 * 1_000_000,
                last_update_ts_us: now,
                last_live_apr_pct: 5.0,
                last_hist24_apr_pct: 5.0,
                last_hist72_apr_pct: 5.0,
                last_exit_basis_bps: 20.0,
                est_cum_funding_usd: 0.5,
                short_move_pct: 0.0,
                min_liq_dist_pct: None,
                min_venue_free_ratio: None,
                stale_live_streak: 0,
                severe_flip_streak: 0,
                last_trade_ts_us: now - 3600 * 1_000_000,
                position_id: "pos-test-07".into(),
                version: 1,
            };
            engine.state.lock().active_positions.push(pos.clone());

            // 1. Start a routine 55-second Maker close holding `engine.action`
            let eng_routine = Arc::clone(&engine);
            let pos_routine = pos.clone();
            let routine_handle = tokio::spawn(async move {
                let _guard = eng_routine.action.lock().await;
                eng_routine
                    .close_carry_position(&pos_routine, "basis_take_profit")
                    .await
            });

            // Wait until passive ALO order is resting
            for _ in 0..40 {
                if place_calls.load(Ordering::SeqCst) >= 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            assert_eq!(place_calls.load(Ordering::SeqCst), 1);

            // 2. Price spikes +60% (50 -> 80) triggering `short_squeeze_guard` while 55s Maker is resting!
            {
                let mut b = books.write();
                b.get_mut(&(VenueId::HlMain, "KIOXIA".into()))
                    .unwrap()
                    .apply_snapshot(vec![(79.99, 100.0)], vec![(80.01, 100.0)], 2);
                b.get_mut(&(VenueId::LighterMain, "KIOXIA".into()))
                    .unwrap()
                    .apply_snapshot(vec![(79.99, 100.0)], vec![(80.01, 100.0)], 2);
            }

            // 3. Independent lock-free detection runs immediately (<< 20s) WITHOUT waiting for 55s Maker!
            let detect_t0 = Instant::now();
            let detected = engine.detect_emergency_liq_guards();
            assert!(detect_t0.elapsed() < Duration::from_millis(200));
            assert_eq!(detected.len(), 1);
            assert_eq!(detected[0].1, "short_squeeze_guard");

            // 4. Signal emergency preemption -> routine 55s Maker cancels & finishes cleanly in < 3s!
            let preempt_t0 = Instant::now();
            engine.emergency_preempt.store(true, Ordering::SeqCst);
            let _action = engine.action.lock().await;
            let wait_elapsed = preempt_t0.elapsed();
            assert!(
                wait_elapsed < Duration::from_secs(3),
                "expected preemption in <3s (not 55s!), took {:?}",
                wait_elapsed
            );
            assert!(cancel_calls.load(Ordering::SeqCst) >= 1);

            // 5. Re-detect fresh real remaining position & execute emergency close with zero concurrency
            let confirmed = engine.detect_emergency_liq_guards();
            assert_eq!(confirmed.len(), 1);
            engine.execute_emergency_exits(confirmed).await;
            drop(_action);
            engine.emergency_preempt.store(false, Ordering::SeqCst);
            let _ = routine_handle.await;

            // Zero concurrent execution & emergency closed exact real remaining qty!
            assert_eq!(max_concurrent_execs.load(Ordering::SeqCst), 1);
            let hl_takers = hl_taker_qtys.lock().clone();
            assert_eq!(hl_takers.len(), 1);
            assert!(
                (hl_takers[0] - expected_emergency_qty).abs() < 1e-6,
                "expected emergency close qty {expected_emergency_qty}, got {:?}",
                hl_takers
            );
            assert!(engine.state.lock().active_positions.is_empty());
            let _ = std::fs::remove_dir_all(&tmp_dir);
        }

        // Case A: clean cancel during 55s wait -> emergency closes full 10.0
        run_case(0.0, 10.0).await;
        // Case B: 4.0 cancel-race fill during preemption -> leg 2 hedges 4.0 first, then emergency closes real remaining 6.0!
        run_case(4.0, 6.0).await;
    }

    #[test]
    fn test_partial_close_accounting_and_basis_convergence_tp_guards() {
        let mut cfg = CarryStrategyConfig::default();
        cfg.basis.live_exit_min_threshold_bps = 10.0;

        // 1. basis_convergence_tp NEVER falls back to dual-Taker IOC and defers on >12bp hedge impact.
        assert!(!allow_taker_fallback_on_close("basis_convergence_tp", true));
        assert!(!should_defer_soft_close_thin_book_with_edge(
            "basis_convergence_tp",
            10.0,
            12.0,
            15.0,
            1.0,
        ));
        assert!(should_defer_soft_close_thin_book_with_edge(
            "basis_convergence_tp",
            14.0,
            12.0,
            15.0,
            1.0,
        ));

        let pos = CarryPosition {
            symbol: "KIOXIA".into(),
            short_venue: VenueId::PopDex,
            long_venue: VenueId::LighterMain,
            qty: 100.0,
            notional_usd: 1000.0,
            short_entry_px: 10.0,
            long_entry_px: 9.995,
            entry_basis_bps: 5.0,
            roundtrip_fee_bps: 4.0,
            opened_ts_us: 1_000_000,
            last_update_ts_us: 2_000_000,
            last_live_apr_pct: 5.0,
            last_hist24_apr_pct: 5.0,
            last_hist72_apr_pct: 5.0,
            last_exit_basis_bps: 12.0,
            est_cum_funding_usd: 2.00,
            short_move_pct: 0.0,
            min_liq_dist_pct: None,
            min_venue_free_ratio: None,
            stale_live_streak: 0,
            severe_flip_streak: 0,
            last_trade_ts_us: 1_000_000,
            position_id: "pos-partial-1".into(),
            version: 1,
        };
        // min_keep_net = 10 - 2 = 8bp; floor = 8 + 4 - 5 = +7bp
        assert!((soft_close_min_basis_bps(&cfg, &pos, "basis_convergence_tp", 2.0, 0.0) - 7.0).abs() < 1e-9);

        // 2. Planned 40% partial close retains 60% qty/notional/funding and bumps version without freeing slot.
        let mut active = vec![pos.clone()];
        let acct_part = compute_close_accounting(
            pos.short_venue,
            pos.long_venue,
            100.0,
            40.0,
            40.0,
            40.0,
            true,
            2.00,
            10.0,
            0.15,
        );
        assert!(acct_part.matched_legs);
        assert!((acct_part.realized_funding_usd - 0.80).abs() < 1e-9);
        assert!((acct_part.pos_rem_qty - 60.0).abs() < 1e-9);
        assert!((acct_part.order_unmatched_qty - 0.0).abs() < 1e-9);
        assert!(matches!(
            acct_part.outcome,
            CloseOutcome::PartiallyReduced {
                matched_qty,
                order_unmatched_qty,
                position_remaining_qty,
                dust_remaining: false,
            } if (matched_qty - 40.0).abs() < 1e-9
                && order_unmatched_qty.abs() < 1e-9
                && (position_remaining_qty - 60.0).abs() < 1e-9
        ));
        let removed = apply_close_accounting_to_state(&mut active, &pos, 100.0, &acct_part, 9_999_000);
        assert!(!removed);
        assert_eq!(active.len(), 1);
        assert!((active[0].qty - 60.0).abs() < 1e-9);
        assert!((active[0].notional_usd - 600.0).abs() < 1e-9);
        assert!((active[0].est_cum_funding_usd - 1.20).abs() < 1e-9);
        assert_eq!(active[0].version, 2);
        assert_eq!(active[0].last_trade_ts_us, 9_999_000);

        // 3. Full close of remaining 60.0 realizes remaining $1.20 funding and frees the slot.
        let pos_v2 = active[0].clone();
        let acct_full = compute_close_accounting(
            pos_v2.short_venue,
            pos_v2.long_venue,
            60.0,
            60.0,
            60.0,
            60.0,
            true,
            pos_v2.est_cum_funding_usd,
            10.0,
            0.15,
        );
        assert!((acct_full.realized_funding_usd - 1.20).abs() < 1e-9);
        assert!(matches!(
            acct_full.outcome,
            CloseOutcome::FullyClosed { matched_qty } if (matched_qty - 60.0).abs() < 1e-9
        ));
        let removed_full = apply_close_accounting_to_state(&mut active, &pos_v2, 60.0, &acct_full, 10_500_000);
        assert!(removed_full);
        assert!(active.is_empty());

        // 4. Unhedged Leg-2 miss keeps position tracked and reports exact NeedsReconcile repair leg.
        let mut active_imb = vec![pos.clone()];
        let acct_imb = compute_close_accounting(
            pos.short_venue,
            pos.long_venue,
            100.0,
            40.0,
            40.0,
            0.0,
            true,
            2.00,
            10.0,
            0.15,
        );
        assert!(!acct_imb.matched_legs);
        assert!(matches!(
            acct_imb.outcome,
            CloseOutcome::NeedsReconcile {
                matched_qty,
                short_remaining_qty,
                long_remaining_qty,
                repair_venue,
                repair_side,
                repair_qty,
                ..
            } if matched_qty.abs() < 1e-9
                && (short_remaining_qty - 60.0).abs() < 1e-9
                && (long_remaining_qty - 100.0).abs() < 1e-9
                && repair_venue == VenueId::LighterMain
                && repair_side == Side::Sell
                && (repair_qty - 40.0).abs() < 1e-9
        ));
        let removed_imb = apply_close_accounting_to_state(&mut active_imb, &pos, 100.0, &acct_imb, 11_000_000);
        assert!(!removed_imb);
        assert_eq!(active_imb.len(), 1);
        assert_eq!(active_imb[0].version, 2);
    }

    #[test]
    fn test_goal_b_entry_allowed_venues_and_low_fee_gate() {
        let mut cfg = test_cfg();
        cfg.entry_allowed_venues = vec![VenueId::HlMain, VenueId::LighterMain, VenueId::Bulk];
        cfg.max_default_rt_fee_bps = 6.0;
        cfg.min_entry_apr_pct = 55.0;
        cfg.min_hist_apr_pct = 35.0;

        let s_f = VenueFundingData {
            live_apr_pct: 70.0,
            avg24_apr_pct: 50.0,
            avg72_apr_pct: 40.0,
            vol_24h_usd: Some(2_000_000.0),
            has_hist: true,
        };
        let l_f = VenueFundingData {
            live_apr_pct: 5.0,
            avg24_apr_pct: 5.0,
            avg72_apr_pct: 5.0,
            vol_24h_usd: Some(2_000_000.0),
            has_hist: true,
        };

        // Non-allowed venue (Backpack) must be blocked for new opens.
        let q_bp = score_carry_pair(
            &cfg,
            "TEST",
            VenueId::HlMain,
            VenueId::Backpack,
            &s_f,
            &l_f,
            10.0,
            10.0,
            2.0,
            2.0,
            5000.0,
            5000.0,
            1.5,
            2.0,
        );
        assert!(!q_bp.eligible);
        assert_eq!(q_bp.reason, "venue_paused_entry");

        // Allowed venues with RT fee > 6.0bp (e.g. 9.0bp) and <80% hist APR / <8bp entry basis must be blocked.
        let q_hi_fee = score_carry_pair(
            &cfg,
            "TEST",
            VenueId::HlMain,
            VenueId::Bulk,
            &s_f,
            &l_f,
            10.0,
            10.0,
            2.0,
            2.0,
            5000.0,
            5000.0,
            4.5,
            0.0,
        );
        assert!(!q_hi_fee.eligible);
        assert!(q_hi_fee.reason.starts_with("high_fee"), "got {}", q_hi_fee.reason);

        // Allowed venues with <= 6.0bp RT fee (HL Maker 1.5bp + Lighter 0bp = 3.0bp RT) pass cleanly.
        let q_ok = score_carry_pair(
            &cfg,
            "TEST",
            VenueId::HlMain,
            VenueId::LighterMain,
            &s_f,
            &l_f,
            10.0,
            10.0,
            2.0,
            2.0,
            5000.0,
            5000.0,
            1.5,
            0.0,
        );
        assert!(q_ok.eligible, "expected eligible, got {}", q_ok.reason);
    }

    #[test]
    fn test_goal_b_legacy_draining_positions_do_not_block_core_slots() {
        let mut cfg = test_cfg();
        cfg.entry_allowed_venues = vec![VenueId::HlMain, VenueId::LighterMain, VenueId::Bulk];
        cfg.max_active_positions = 6;
        let eq_syms: HashSet<String> = ["MU", "MRNA"].iter().map(|s| s.to_string()).collect();

        let mk_pos = |sym: &str, sv: VenueId, lv: VenueId| CarryPosition {
            symbol: sym.into(),
            short_venue: sv,
            long_venue: lv,
            qty: 10.0,
            notional_usd: 300.0,
            short_entry_px: 10.0,
            long_entry_px: 10.0,
            entry_basis_bps: 0.0,
            roundtrip_fee_bps: 3.0,
            opened_ts_us: 0,
            last_update_ts_us: 0,
            last_live_apr_pct: 60.0,
            last_hist24_apr_pct: 40.0,
            last_hist72_apr_pct: 40.0,
            last_exit_basis_bps: 0.0,
            est_cum_funding_usd: 0.0,
            short_move_pct: 0.0,
            min_liq_dist_pct: None,
            min_venue_free_ratio: None,
            stale_live_streak: 0,
            severe_flip_streak: 0,
            last_trade_ts_us: 0,
            position_id: format!("test-{sym}"),
            version: 1,
        };

        let positions = vec![
            // 4 core positions
            mk_pos("MON", VenueId::LighterMain, VenueId::HlMain),
            mk_pos("LTC", VenueId::HlMain, VenueId::Bulk),
            mk_pos("MEGA", VenueId::Bulk, VenueId::HlMain),
            mk_pos("BIO", VenueId::LighterMain, VenueId::HlMain),
            // 5 legacy paused-venue draining positions
            mk_pos("VVV", VenueId::Arcus, VenueId::LighterMain),
            mk_pos("MU", VenueId::Bulk, VenueId::PopDex),
            mk_pos("MRNA", VenueId::HlXyz, VenueId::Arcus),
            mk_pos("W", VenueId::Backpack, VenueId::HlMain),
            mk_pos("CC", VenueId::Backpack, VenueId::HlMain),
        ];

        let (core_cr, core_eq) = count_entry_slots(&cfg, &eq_syms, &positions);
        assert_eq!(core_cr, 4, "only core-venue crypto positions should consume entry slots");
        assert_eq!(core_eq, 0, "legacy equity positions on paused venues should not consume entry slots");

        // When entry_allowed_venues is empty, every position counts as usual.
        cfg.entry_allowed_venues.clear();
        let (all_cr, all_eq) = count_entry_slots(&cfg, &eq_syms, &positions);
        assert_eq!(all_cr, 7);
        assert_eq!(all_eq, 2);
    }

    #[test]
    fn test_goal_b_long_hold_keeps_hostile_exit_guard_active() {
        let mut cfg = test_cfg();
        cfg.min_hold_hours = 72.0;
        cfg.exit_apr_pct = 0.0;
        let pos = CarryPosition {
            symbol: "VVV".into(),
            short_venue: VenueId::LighterMain,
            long_venue: VenueId::HlMain,
            qty: 10.0,
            notional_usd: 500.0,
            short_entry_px: 50.0,
            long_entry_px: 50.0,
            entry_basis_bps: 2.0,
            roundtrip_fee_bps: 3.0,
            opened_ts_us: 0,
            last_update_ts_us: 0,
            last_live_apr_pct: -1.0,
            last_hist24_apr_pct: -1.0,
            last_hist72_apr_pct: 5.0,
            last_exit_basis_bps: -12.0,
            est_cum_funding_usd: 0.5,
            short_move_pct: 0.0,
            min_liq_dist_pct: None,
            min_venue_free_ratio: None,
            stale_live_streak: 0,
            severe_flip_streak: 0,
            last_trade_ts_us: 0,
            position_id: "test".into(),
            version: 1,
        };
        // At 80h (< 108h loss_guard_hours), hostile exit basis (-12bp) must NOT dump on apr_decay!
        let now_80h = 80_i64 * 3_600_000_000;
        let dec = evaluate_carry_exit(&cfg, &pos, now_80h, -1.0, -1.0, -12.0, None, false);
        assert_eq!(dec, ExitDecision::Hold);

        // Even at 140h (> 108h loss_guard_hours), a non-inverted position without >=10bp structural entry
        // must defer apr_decay when exit basis is < -6.0bp, and cap soft_close_min_basis_bps at -6.0bp.
        let now_140h = 140_i64 * 3_600_000_000;
        assert_eq!(
            evaluate_carry_exit(&cfg, &pos, now_140h, -1.0, -1.0, -8.5, None, false),
            ExitDecision::Hold
        );
        assert_eq!(
            evaluate_carry_exit(&cfg, &pos, now_140h, -1.0, -1.0, -5.5, None, false),
            ExitDecision::Exit("apr_decay")
        );
        let floor_140h = soft_close_min_basis_bps(&cfg, &pos, "apr_decay", 140.0, 10.0);
        assert!(
            (floor_140h - (-6.0)).abs() < 1e-9,
            "expected -6.0bp cap with +2bp entry credit, got {floor_140h}"
        );
        let mut zero_entry_pos = pos.clone();
        zero_entry_pos.entry_basis_bps = 0.0;
        let floor_zero = soft_close_min_basis_bps(&cfg, &zero_entry_pos, "apr_decay", 180.0, 10.0);
        assert!(
            (floor_zero - (-4.0)).abs() < 1e-9,
            "expected -4.0bp strict floor with 0bp entry even at 180h, got {floor_zero}"
        );
    }
}
