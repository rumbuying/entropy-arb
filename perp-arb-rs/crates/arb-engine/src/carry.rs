use crate::risk::RiskManager;
use arb_core::{
    now_ms, now_us, AssetClass, CarryCandidateConfig, CarryStrategyConfig, InstrumentSpec, Side,
    UsEquitySession, VenueId,
};
use arb_telemetry::{Telemetry, TradeLogRecord};
use arb_venues::arcus::ARCUS_REST_URL;
use arb_venues::hyperliquid::HL_API_URL;
use arb_venues::lighter::{LIGHTER_MAIN_REST_URL, LIGHTER_RH_REST_URL};
use arb_venues::popdex::{
    fetch_popdex_all_tickers, fetch_popdex_funding_history, POPDEX_USER_AGENT,
};
use arb_venues::{ExchangeAdapter, SharedBooks, SharedSpecs, TakerOrderReq};
use chrono::Utc;
use parking_lot::Mutex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

const HOURS_PER_YEAR: f64 = 8760.0;
const BINANCE_USDCUSDT_URL: &str = "https://api.binance.com/api/v3/ticker/bookTicker?symbol=USDCUSDT";

fn default_usdt_usd_rate() -> f64 {
    1.0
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
}

/// Scanned candidate summary surfaced to logs and the read-only dashboard.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CarryCandidateQuote {
    pub symbol: String,
    pub short_venue: VenueId,
    pub long_venue: VenueId,
    pub live_apr_pct: f64,
    pub hist24_apr_pct: f64,
    pub hist72_apr_pct: f64,
    pub hist_apr_pct: f64,
    pub composite_apr_pct: f64,
    pub score_apr_pct: f64,
    pub entry_basis_bps: f64,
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

/// Persisted portfolio + scanner snapshot (`logs/carry_state.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CarryStateFile {
    pub updated_ts_us: i64,
    pub enabled: bool,
    pub rebalance_interval_sec: u64,
    pub max_active_positions: usize,
    pub position_notional_usd: f64,
    pub portfolio_notional_usd: f64,
    pub weighted_live_apr_pct: f64,
    pub weighted_hist_apr_pct: f64,
    pub est_daily_usd: f64,
    pub total_est_accrued_usd: f64,
    pub active_positions: Vec<CarryPosition>,
    pub top_candidates: Vec<CarryCandidateQuote>,
    /// Live USDT/USD conversion rate used to normalize PopDEX USDT quotes against USDC venues.
    #[serde(default = "default_usdt_usd_rate")]
    pub usdt_usd_rate: f64,
    /// Compact rolling observations for Arcus funding (epoch_sec, apr_pct).
    /// Persisted separately in `logs/arcus_funding_history.json` so `carry_state.json` stays tiny (~8KB);
    /// `#[serde(default, skip_serializing)]` allows seamless one-time migration from legacy `carry_state.json`.
    #[serde(default, skip_serializing)]
    pub arcus_history: HashMap<String, Vec<(i64, f64)>>,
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
}

/// Pure single-leg anti-liquidation guard evaluator (unit-testable, zero I/O).
/// Catches cross-exchange margin exhaustion even when combined Delta-neutral PnL == $0!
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

    let s_liq_dist = match (short_mark_px, short_liq_px) {
        (Some(m), Some(lp)) if m > 0.0 && lp > 0.0 => Some(((lp - m) / m * 100.0).max(0.0)),
        _ => None,
    };
    let l_liq_dist = match (long_mark_px, long_liq_px) {
        (Some(m), Some(lp)) if m > 0.0 && lp > 0.0 => Some(((m - lp) / m * 100.0).max(0.0)),
        _ => None,
    };
    let min_liq_dist_pct = match (s_liq_dist, l_liq_dist) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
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
    };

    // 1. Short-leg parabolic squeeze guard (caps short loss long before liquidation)
    if cfg.max_adverse_move_pct > 0.0 && short_move_pct >= cfg.max_adverse_move_pct {
        return (ExitDecision::Exit("short_squeeze_guard"), snap);
    }
    // 2. Long-leg crash guard
    if cfg.max_adverse_move_pct > 0.0 && long_move_pct <= -cfg.max_adverse_move_pct {
        return (ExitDecision::Exit("long_crash_guard"), snap);
    }
    // 3. Authoritative on-chain liquidation distance guard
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

/// Pure scoring function for a `(short_venue, long_venue)` Carry pair (unit-testable).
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
    let live_apr = short_f.live_apr_pct - long_f.live_apr_pct;
    let hist24 = short_f.avg24_apr_pct - long_f.avg24_apr_pct;
    let hist72 = short_f.avg72_apr_pct - long_f.avg72_apr_pct;
    let hist_apr = 0.65 * hist24 + 0.35 * hist72;
    let composite_apr = 0.5 * live_apr + 0.5 * hist_apr;

    let entry_basis_bps = if short_bid > 0.0 && long_ask > 0.0 {
        (short_bid / long_ask - 1.0) * 1e4
    } else {
        -999.0
    };
    let roundtrip_fee_bps = 2.0 * (short_taker_fee_bps + long_taker_fee_bps);
    let est_cost_bps = (roundtrip_fee_bps - entry_basis_bps).max(0.0);
    let hourly_carry_bps = composite_apr.max(0.0) * 100.0 / HOURS_PER_YEAR;
    let payback_hours = if hourly_carry_bps > 1e-6 {
        est_cost_bps / hourly_carry_bps
    } else {
        9999.0
    };
    // Fee- and basis-adjusted 7-day annualized ranking score
    let net_7d_drag_apr =
        (roundtrip_fee_bps - entry_basis_bps.clamp(-20.0, 20.0)) / 100.0 * (365.0 / 7.0);
    let score_apr = composite_apr - net_7d_drag_apr;

    let min_vol_usd = match (short_f.vol_24h_usd, long_f.vol_24h_usd) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    let req_depth = cfg.position_notional_usd * 1.25;
    let mut reason = "ok".to_string();
    let mut eligible = true;

    if live_apr < cfg.min_entry_apr_pct {
        eligible = false;
        reason = format!("live_apr<{:.0}%", cfg.min_entry_apr_pct);
    } else if hist_apr < cfg.min_hist_apr_pct {
        eligible = false;
        reason = format!("hist_apr<{:.0}%", cfg.min_hist_apr_pct);
    } else if entry_basis_bps < -cfg.max_entry_adverse_basis_bps {
        eligible = false;
        reason = format!("basis<{:.0}bp", -cfg.max_entry_adverse_basis_bps);
    } else if roundtrip_fee_bps > MAX_DEFAULT_RT_FEE_BPS
        && entry_basis_bps < HIGH_FEE_MIN_ENTRY_BASIS_BPS
        && hist24 < HIGH_FEE_MIN_HIST24_APR
    {
        eligible = false;
        reason = format!("high_fee({:.1}bp)", roundtrip_fee_bps);
    } else if payback_hours > cfg.max_payback_hours {
        eligible = false;
        reason = format!("payback>{:.0}h", cfg.max_payback_hours);
    } else if short_spread_bps > cfg.max_leg_spread_bps || long_spread_bps > cfg.max_leg_spread_bps
    {
        eligible = false;
        reason = format!("spread>{:.0}bp", cfg.max_leg_spread_bps);
    } else if short_bid_depth_usd < req_depth || long_ask_depth_usd < req_depth {
        eligible = false;
        reason = format!("depth<${:.0}", req_depth);
    } else if let Some(v) = min_vol_usd {
        if v < cfg.min_24h_vol_usd {
            eligible = false;
            reason = format!("vol<${:.0}k", cfg.min_24h_vol_usd / 1000.0);
        }
    }

    CarryCandidateQuote {
        symbol: symbol.to_string(),
        short_venue,
        long_venue,
        live_apr_pct: live_apr,
        hist24_apr_pct: hist24,
        hist72_apr_pct: hist72,
        hist_apr_pct: hist_apr,
        composite_apr_pct: composite_apr,
        score_apr_pct: score_apr,
        entry_basis_bps,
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

/// Pure exit decision evaluator (unit-testable).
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

    // 2. Basis windfall take-profit when funding has softened below 12% APR
    let net_basis_pnl_bps = (pos.entry_basis_bps + exit_basis_bps) - pos.roundtrip_fee_bps;
    let est_cum_funding_bps = if pos.notional_usd > 1e-6 {
        pos.est_cum_funding_usd / pos.notional_usd * 1e4
    } else {
        0.0
    };
    let total_exit_net_bps = net_basis_pnl_bps + est_cum_funding_bps;
    if net_basis_pnl_bps >= cfg.take_profit_basis_bps && live_spread_apr < 12.0 {
        return ExitDecision::Exit("basis_take_profit");
    }

    // 3. Soft decay exit (respects minimum hold period so fees are amortized first)
    if held_hours >= cfg.min_hold_hours
        && live_spread_apr < cfg.exit_apr_pct
        && hist24_spread_apr < cfg.exit_apr_pct
    {
        return ExitDecision::Exit("apr_decay");
    }

    // 3b. Stale zero-APR escape: ONLY after >= 24h hold, when 24h history has also cooled (< 12%),
    //     live spread has stayed collapsed (< 3% APR) for >= 6 consecutive scans (30 min),
    //     AND exit basis is clean (>= -4bp) or round-trip net basis is near breakeven (>= -2bp).
    //     Prevents single-scan 1h dips from whipsawing durable high-hist24 positions into wide spreads.
    let stale_live_hours = (cfg.min_hold_hours * 3.0).max(STALE_LIVE_MIN_HOURS);
    let stale_live_apr = (cfg.exit_apr_pct * 0.5).min(3.0);
    if held_hours >= stale_live_hours
        && live_spread_apr < stale_live_apr
        && hist24_spread_apr < STALE_LIVE_MAX_HIST24_APR
        && pos.stale_live_streak >= STALE_LIVE_REQUIRED_STREAK
        && (exit_basis_bps >= STALE_LIVE_MIN_EXIT_BASIS_BPS
            || net_basis_pnl_bps >= STALE_LIVE_MIN_NET_BASIS_BPS)
    {
        return ExitDecision::Exit("apr_decay_live");
    }

    // 4. Cost-aware smart rotation: ONLY rotate when portfolio is full, current position has
    //    decayed (< 10% APR), closing now is strictly net-profitable (accrued funding + round-trip
    //    net basis > 0bp — never realize a loss just to chase another pair!), exit basis is clean
    //    (>= -4bp), replacement has durable historical APR (>= 25%), AND switching cost pays back
    //    <= max_payback_hours.
    if portfolio_full && held_hours >= (cfg.min_hold_hours * 2.0).max(16.0) {
        let cur_eff_apr = live_spread_apr.max(hist24_spread_apr);
        if cur_eff_apr < SMART_ROT_MAX_CUR_APR
            && exit_basis_bps >= SMART_ROT_MIN_EXIT_BASIS_BPS
            && total_exit_net_bps > SMART_ROT_MIN_NET_PROFIT_BPS
        {
            if let Some(alt) = best_alt {
                let apr_gain = alt.score_apr_pct - cur_eff_apr;
                if apr_gain >= 35.0 && alt.hist_apr_pct >= 25.0 {
                    let exit_cost_bps = (0.5 * pos.roundtrip_fee_bps - exit_basis_bps).max(0.0);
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

/// Mode A — 24/7 Cross-Venue Funding-Rate + Basis Carry Allocator.
pub struct FundingCarryEngine {
    cfg: CarryStrategyConfig,
    book_stale_ms: i64,
    shadow_mode: bool,
    state_path: String,
    arcus_history_path: String,
    candidate_symbols: HashSet<String>,
    equity_symbols: HashSet<String>,
    excluded_symbols: HashSet<String>,
    http: Client,
    books: SharedBooks,
    specs: SharedSpecs,
    adapters: HashMap<VenueId, Arc<dyn ExchangeAdapter>>,
    risk: Arc<Mutex<RiskManager>>,
    telemetry: Arc<Telemetry>,
    state: Arc<Mutex<CarryStateFile>>,
    hist_cache: Mutex<HashMap<(VenueId, String), HistCacheEntry>>,
    usdt_usd_rate: Mutex<f64>,
    cloid_seq: AtomicU64,
}

impl FundingCarryEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: CarryStrategyConfig,
        book_stale_ms: i64,
        shadow_mode: bool,
        log_dir: &str,
        excluded_symbols: HashSet<String>,
        books: SharedBooks,
        specs: SharedSpecs,
        adapters: HashMap<VenueId, Arc<dyn ExchangeAdapter>>,
        risk: Arc<Mutex<RiskManager>>,
        telemetry: Arc<Telemetry>,
    ) -> Arc<Self> {
        let state_path = format!("{}/carry_state.json", log_dir);
        let arcus_history_path = format!("{}/arcus_funding_history.json", log_dir);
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
        let mut loaded = Self::load_state(&state_path, &arcus_history_path, &candidate_symbols);
        loaded.enabled = cfg.enabled;
        loaded.rebalance_interval_sec = cfg.rebalance_interval_sec;
        loaded.max_active_positions = cfg.max_active_positions;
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
        Arc::new(Self {
            cfg,
            book_stale_ms,
            shadow_mode,
            state_path,
            arcus_history_path,
            candidate_symbols,
            equity_symbols,
            excluded_symbols,
            http,
            books,
            specs,
            adapters,
            risk,
            telemetry,
            state: Arc::new(Mutex::new(loaded)),
            hist_cache: Mutex::new(HashMap::new()),
            usdt_usd_rate: Mutex::new(initial_usdt_fx),
            cloid_seq: AtomicU64::new((now_us().max(1) as u64) & 0xFFFF_FFFF_FFFF),
        })
    }

    fn load_state(
        path: &str,
        arcus_history_path: &str,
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

        // Load Arcus funding history from dedicated compact file if available; otherwise migrate
        // any legacy embedded `arcus_history` loaded from `carry_state.json`.
        if let Ok(raw_hist) = std::fs::read_to_string(arcus_history_path) {
            match serde_json::from_str::<HashMap<String, Vec<(i64, f64)>>>(&raw_hist) {
                Ok(h) => {
                    st.arcus_history = h;
                }
                Err(e) => warn!("[CARRY] failed to parse {}: {}", arcus_history_path, e),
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
        let hist = self.state.lock().arcus_history.clone();
        if let Ok(json) = serde_json::to_string(&hist) {
            if let Some(parent) = std::path::Path::new(&self.arcus_history_path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let tmp = format!("{}.tmp", self.arcus_history_path);
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &self.arcus_history_path);
            }
        }
    }

    pub fn is_active_symbol(&self, symbol: &str) -> bool {
        self.state
            .lock()
            .active_positions
            .iter()
            .any(|p| p.symbol.eq_ignore_ascii_case(symbol))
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

    fn next_cloid(&self, venue: VenueId) -> String {
        let id = self.cloid_seq.fetch_add(1, Ordering::Relaxed) + 1;
        match venue {
            VenueId::EntropyIo | VenueId::HlMain => format!("0x{:032x}", id),
            VenueId::PopDex => format!("carry-pd-{id}"),
            _ => format!("carry-{id}"),
        }
    }

    /// Background task spawned by `ArbEngine::run`. Runs initial scan shortly after boot,
    /// then scans & rebalances every `rebalance_interval_sec` without ever blocking Mode B!
    pub fn spawn(self: &Arc<Self>, mut shutdown: watch::Receiver<bool>) {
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
            // Fast 15s zero-REST local anti-liquidation safety loop (catches short squeezes immediately!)
            let mut safety_iv = tokio::time::interval(Duration::from_secs(15));
            safety_iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            safety_iv.tick().await;
            loop {
                tokio::select! {
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            info!("[CARRY] shutdown received — persisting state and stopping");
                            this.persist_state();
                            break;
                        }
                    }
                    _ = safety_iv.tick() => {
                        if *shutdown.borrow() {
                            break;
                        }
                        this.check_emergency_liq_guards().await;
                    }
                    _ = iv.tick() => {
                        if *shutdown.borrow() {
                            break;
                        }
                        if let Err(e) = this.step_once().await {
                            warn!("[CARRY] scan cycle error: {}", e);
                        }
                    }
                }
            }
        });
    }

    /// 15-second zero-REST single-leg anti-liquidation escape valve.
    /// Reads ONLY local WS books + reconciled RiskManager margin/liq snapshots.
    async fn check_emergency_liq_guards(&self) {
        let active: Vec<CarryPosition> = self.state.lock().active_positions.clone();
        if active.is_empty() {
            return;
        }

        let mut immediate_exits: Vec<(CarryPosition, &'static str, SingleLegSafetySnapshot)> =
            Vec::new();
        // Group venue-margin-distressed exits by venue so we unwind only the single riskiest position
        // per distressed venue per 15s cycle (avoiding needless liquidation of healthy positions!).
        let mut margin_distressed: HashMap<VenueId, (f64, CarryPosition, SingleLegSafetySnapshot)> =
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
            let (s_liq, l_liq, s_free, l_free) = {
                let rm = self.risk.lock();
                (
                    rm.liq_price(pos.short_venue, &pos.symbol),
                    rm.liq_price(pos.long_venue, &pos.symbol),
                    rm.effective_free_margin_ratio(pos.short_venue),
                    rm.effective_free_margin_ratio(pos.long_venue),
                )
            };

            let (dec, snap) = evaluate_single_leg_safety(
                &self.cfg, &pos, s_mark, l_mark, s_liq, l_liq, s_free, l_free,
            );
            telemetry_updates.push((pos.symbol.clone(), snap));

            match dec {
                ExitDecision::Hold => {}
                ExitDecision::Exit("low_venue_margin_guard") => {
                    if let Some(dv) = snap.distressed_venue {
                        // Score riskiest position on this venue: prefer the losing leg (short rising or long falling)
                        let stress = if dv == pos.short_venue {
                            snap.short_move_pct
                        } else {
                            -snap.long_move_pct
                        };
                        let replace = margin_distressed
                            .get(&dv)
                            .map(|(prev_s, _, _)| stress > *prev_s)
                            .unwrap_or(true);
                        if replace {
                            margin_distressed.insert(dv, (stress, pos, snap));
                        }
                    }
                }
                ExitDecision::Exit(reason) => {
                    immediate_exits.push((pos, reason, snap));
                }
            }
        }

        // Persist updated live safety metrics back into state (visible immediately in carry_state.json)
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

        for (_, (_, pos, snap)) in margin_distressed {
            if !immediate_exits.iter().any(|(p, _, _)| p.symbol == pos.symbol) {
                immediate_exits.push((pos, "low_venue_margin_guard", snap));
            }
        }

        if immediate_exits.is_empty() {
            // Persist fresh 15s safety telemetry so the read-only dashboard displays live liq distances
            self.persist_state();
            return;
        }

        for (pos, reason, snap) in immediate_exits {
            warn!(
                "[CARRY-SAFETY-EXIT] {} ({} S / {} L) TRIGGERED reason={} | short_move={:+.1}% long_move={:+.1}% min_liq_dist={:?}% min_free_margin={:?}%",
                pos.symbol,
                pos.short_venue,
                pos.long_venue,
                reason,
                snap.short_move_pct,
                snap.long_move_pct,
                snap.min_liq_dist_pct.map(|x| (x * 10.0).round() / 10.0),
                snap.min_venue_free_ratio.map(|x| (x * 1000.0).round() / 10.0),
            );
            if self.shadow_mode {
                continue;
            }
            self.telemetry.notify_telegram(format!(
                "[CARRY-SAFETY-EXIT] {} reason={} short_move={:+.1}% liq_dist={:?}%",
                pos.symbol, reason, snap.short_move_pct, snap.min_liq_dist_pct
            ));
            self.close_carry_position(&pos, reason).await;
            // Pause this symbol for 1 hour so we don't immediately re-enter the same volatile squeeze
            self.risk.lock().pause_symbol(&pos.symbol, 3600);
        }
        self.persist_state();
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
                if *v == VenueId::Arcus
                    && (self.candidate_symbols.is_empty()
                        || self.candidate_symbols.contains(sym)
                        || active_syms.contains(sym))
                {
                    let hist = st.arcus_history.entry(sym.clone()).or_default();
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
        for c in &self.cfg.candidates {
            if self.excluded_symbols.contains(&c.symbol.to_uppercase()) {
                continue;
            }
            // Fetch history if ANY pair on this candidate has live spread >= 12%
            let mut rates = Vec::new();
            for &v in &c.venues {
                if let Some(d) = live_map.get(&(v, c.symbol.clone())) {
                    rates.push((v, d.live_apr_pct));
                }
            }
            if rates.len() >= 2 {
                let min_r = rates.iter().map(|x| x.1).fold(f64::INFINITY, f64::min);
                let max_r = rates.iter().map(|x| x.1).fold(f64::NEG_INFINITY, f64::max);
                if max_r - min_r >= 10.0 {
                    for (v, _) in rates {
                        need_hist.insert((v, c.symbol.clone()));
                    }
                }
            }
        }

        // Populate 24h/72h history for needed (venue, symbol) pairs (cached 15 min)
        let enriched = self.enrich_with_history(live_map, &need_hist, now).await;

        // Score all candidate pairs across live WS orderbooks (USD-normalized for PopDEX USDT FX)
        let mut all_quotes: Vec<CarryCandidateQuote> = Vec::new();
        for c in &self.cfg.candidates {
            if self.excluded_symbols.contains(&c.symbol.to_uppercase()) {
                continue;
            }
            if let Some(best) = self.best_pair_for_candidate(c, &enriched, usdt_fx) {
                all_quotes.push(best);
            }
        }
        all_quotes.sort_by(|a, b| {
            b.eligible
                .cmp(&a.eligible)
                .then_with(|| {
                    b.score_apr_pct
                        .partial_cmp(&a.score_apr_pct)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        });

        // 1. Reconcile active positions against live chain inventory & evaluate exits FIRST!
        self.reconcile_and_process_exits(&enriched, &all_quotes, now, usdt_fx)
            .await;

        // 2. Open new top-ranked eligible Carry positions up to max_active_positions
        if !self.shadow_mode && !self.risk.lock().global_halted {
            let mut opened_this_cycle = 0usize;
            for q in &all_quotes {
                if !q.eligible {
                    continue;
                }
                let (cur_count, already_held) = {
                    let st = self.state.lock();
                    let held = st.active_positions.iter().any(|p| p.symbol == q.symbol);
                    (st.active_positions.len(), held)
                };
                if cur_count >= self.cfg.max_active_positions {
                    break;
                }
                if already_held {
                    continue;
                }
                // Never collide with a live Mode B (or manual) inventory lot that has not finished unwinding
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
                // Check risk gate (unified HL + Lighter RH/Main RPM + free margin ratio)
                let lighter_rpm_ok = [q.short_venue, q.long_venue]
                    .into_iter()
                    .filter(|v| matches!(v, VenueId::LighterRh | VenueId::LighterMain))
                    .all(|v| {
                        self.adapters
                            .get(&v)
                            .map(|a| a.rate_limit_hedge_ok())
                            .unwrap_or(true)
                    });
                let gate = self.risk.lock().can_open_carry(
                    q.short_venue,
                    q.long_venue,
                    &q.symbol,
                    self.cfg.position_notional_usd,
                    lighter_rpm_ok,
                );
                if let Err(why) = gate {
                    debug!("[CARRY] skip open {} ({}->{}) risk={}", q.symbol, q.short_venue, q.long_venue, why);
                    continue;
                }

                // Space sequential entries cleanly to respect HL / Arcus 1/10s drip pools
                if opened_this_cycle > 0 && self.cfg.entry_spacing_sec > 0 {
                    tokio::time::sleep(Duration::from_secs(self.cfg.entry_spacing_sec)).await;
                }

                if self.open_carry_position(q).await {
                    opened_this_cycle += 1;
                }
            }
        }

        // 3. Recompute portfolio KPIs & persist `logs/carry_state.json`
        self.refresh_kpis_and_persist(&all_quotes, now, usdt_fx);
        Ok(())
    }

    async fn fetch_bulk_live_funding(&self) -> HashMap<(VenueId, String), VenueFundingData> {
        let mut out: HashMap<(VenueId, String), VenueFundingData> = HashMap::new();
        let need_hl = self.adapters.contains_key(&VenueId::HlMain);
        let need_io = self.adapters.contains_key(&VenueId::EntropyIo);
        let need_lrh = self.adapters.contains_key(&VenueId::LighterRh);
        let need_lm = self.adapters.contains_key(&VenueId::LighterMain);
        let need_arc = self.adapters.contains_key(&VenueId::Arcus);
        let need_pd = self.adapters.contains_key(&VenueId::PopDex);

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

        let (r_hl, r_io, r_lrh, r_lm, r_arc, r_pd) =
            tokio::join!(f_hl, f_io, f_lrh, f_lm, f_arc, f_pd);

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

        // Parse Entropy hl:io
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
                                (VenueId::EntropyIo, sym),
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

        // Parse Lighter-RH & Lighter-Mainnet (/api/v1/funding-rates reports 8-hour rate!)
        for (vid, resp) in [(VenueId::LighterRh, &r_lrh), (VenueId::LighterMain, &r_lm)] {
            if let Some(list) = resp
                .as_ref()
                .and_then(|v| v.get("funding_rates"))
                .and_then(|x| x.as_array())
            {
                for item in list {
                    if item.get("exchange").and_then(|x| x.as_str()) != Some("lighter") {
                        continue;
                    }
                    let sym = item
                        .get("symbol")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_uppercase();
                    if sym.is_empty() || sym.contains('/') {
                        continue;
                    }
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

        out
    }

    async fn enrich_with_history(
        &self,
        mut map: HashMap<(VenueId, String), VenueFundingData>,
        needed: &HashSet<(VenueId, String)>,
        now: i64,
    ) -> HashMap<(VenueId, String), VenueFundingData> {
        // First apply Arcus persisted rolling history
        {
            let now_s = now / 1_000_000;
            let st = self.state.lock();
            for ((v, sym), data) in map.iter_mut() {
                if *v == VenueId::Arcus {
                    if let Some(pts) = st.arcus_history.get(sym) {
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
        }

        // Fetch HL Main, EntropyIo, and LighterRh 72h histories if stale/missing in cache
        let mut to_fetch = Vec::new();
        {
            let cache = self.hist_cache.lock();
            for key in needed {
                if key.0 == VenueId::Arcus {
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
                VenueId::HlMain | VenueId::EntropyIo => {
                    let coin = spec
                        .as_ref()
                        .map(|s| s.venue_symbol.clone())
                        .unwrap_or_else(|| {
                            if venue == VenueId::EntropyIo {
                                format!("io:{sym}")
                            } else {
                                sym.clone()
                            }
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

    fn best_pair_for_candidate(
        &self,
        cand: &CarryCandidateConfig,
        funding: &HashMap<(VenueId, String), VenueFundingData>,
        usdt_usd_rate: f64,
    ) -> Option<CarryCandidateQuote> {
        let mut best: Option<CarryCandidateQuote> = None;
        let books = self.books.read();
        let specs = self.specs.read();

        for i in 0..cand.venues.len() {
            for j in (i + 1)..cand.venues.len() {
                let v1 = cand.venues[i];
                let v2 = cand.venues[j];
                // Disallow same-family Lighter Mainnet <-> Lighter-RH pairs: funding rates track
                // closely and fleeting 1h divergences quickly collapse to 0% APR.
                if matches!(
                    (v1, v2),
                    (VenueId::LighterMain, VenueId::LighterRh)
                        | (VenueId::LighterRh, VenueId::LighterMain)
                ) {
                    continue;
                }
                if !self.adapters.contains_key(&v1) || !self.adapters.contains_key(&v2) {
                    continue;
                }
                let (Some(f1), Some(f2)) = (
                    funding.get(&(v1, cand.symbol.clone())),
                    funding.get(&(v2, cand.symbol.clone())),
                ) else {
                    continue;
                };
                let (Some(s1), Some(s2)) = (
                    specs.get(&(v1, cand.symbol.clone())),
                    specs.get(&(v2, cand.symbol.clone())),
                ) else {
                    continue;
                };
                let (Some(b1), Some(b2)) = (
                    books
                        .get(&(v1, cand.symbol.clone()))
                        .filter(|b| b.is_fresh(self.book_stale_ms)),
                    books
                        .get(&(v2, cand.symbol.clone()))
                        .filter(|b| b.is_fresh(self.book_stale_ms)),
                ) else {
                    continue;
                };
                let (Some(bbo1), Some(bbo2)) = (b1.bbo(), b2.bbo()) else {
                    continue;
                };

                // Pick higher live APR as short_venue (collects funding when positive; pays less when negative)
                let (sv, lv, sf, lf, sb, lb, sbbo, lbbo, ss, ls) =
                    if f1.live_apr_pct >= f2.live_apr_pct {
                        (v1, v2, f1, f2, b1, b2, bbo1, bbo2, s1, s2)
                    } else {
                        (v2, v1, f2, f1, b2, b1, bbo2, bbo1, s2, s1)
                    };

                // Top-3 L2 depth in USD on the execution sides (selling into short bids, buying into long asks)
                let s_depth = sb.top_bid_depth_usd(3);
                let l_depth = lb.top_ask_depth_usd(3);

                let short_bid_usd = venue_price_to_usd(sv, sbbo.bid_px, usdt_usd_rate);
                let long_ask_usd = venue_price_to_usd(lv, lbbo.ask_px, usdt_usd_rate);
                let mut q = score_carry_pair(
                    &self.cfg,
                    &cand.symbol,
                    sv,
                    lv,
                    sf,
                    lf,
                    short_bid_usd,
                    long_ask_usd,
                    sbbo.spread_bps,
                    lbbo.spread_bps,
                    s_depth,
                    l_depth,
                    ss.taker_fee_bps,
                    ls.taker_fee_bps,
                );
                // US equity carry entries are strictly gated to US Regular session (09:30-15:50 ET)
                // when equity perp orderbooks are tight and deep (never enter on thin after-hours spreads).
                if cand.asset_class == AssetClass::UsEquity
                    && UsEquitySession::at(Utc::now()) != UsEquitySession::Regular
                {
                    q.eligible = false;
                    q.reason = "equity_session_closed".to_string();
                }

                let better = match &best {
                    None => true,
                    Some(prev) => {
                        (q.eligible, q.score_apr_pct) > (prev.eligible, prev.score_apr_pct)
                    }
                };
                if better {
                    best = Some(q);
                }
            }
        }
        best
    }

    async fn reconcile_and_process_exits(
        &self,
        funding: &HashMap<(VenueId, String), VenueFundingData>,
        quotes: &[CarryCandidateQuote],
        now: i64,
        usdt_usd_rate: f64,
    ) {
        let active_snapshot: Vec<CarryPosition> = self.state.lock().active_positions.clone();
        if active_snapshot.is_empty() {
            return;
        }
        let held_syms: HashSet<String> = active_snapshot.iter().map(|p| p.symbol.clone()).collect();
        let best_alt = quotes
            .iter()
            .find(|q| q.eligible && !held_syms.contains(&q.symbol));
        let portfolio_full = active_snapshot.len() >= self.cfg.max_active_positions;

        let mut to_prune: Vec<String> = Vec::new();
        let mut to_exit: Vec<(CarryPosition, &'static str, f64, f64)> = Vec::new();
        // Track smart_rotation candidates separately so at most ONE weakest position rotates per cycle
        let mut rot_candidates: Vec<(CarryPosition, f64, f64, f64)> = Vec::new();

        for mut pos in active_snapshot {
            // 1. Check live chain inventory (only prune after 45s post-open so reconcile has run)
            let age_s = (now - pos.opened_ts_us) / 1_000_000;
            if age_s >= 45 {
                let (s_pos, l_pos) = {
                    let rm = self.risk.lock();
                    (
                        rm.position(pos.short_venue, &pos.symbol),
                        rm.position(pos.long_venue, &pos.symbol),
                    )
                };
                let min_b = self
                    .specs
                    .read()
                    .get(&(pos.short_venue, pos.symbol.clone()))
                    .map(|s| s.min_base)
                    .unwrap_or(1e-6);
                if s_pos.abs() < min_b * 0.5 && l_pos.abs() < min_b * 0.5 {
                    info!("[CARRY] {} already flat on-chain — pruning from state", pos.symbol);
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
            pos.est_cum_funding_usd += pos.notional_usd * (live_spr / 100.0) * (dt_hours / HOURS_PER_YEAR);
            pos.last_live_apr_pct = live_spr;
            pos.last_hist24_apr_pct = h24_spr;
            pos.last_hist72_apr_pct = h72_spr;
            pos.last_update_ts_us = now;

            // Refresh live roundtrip fee from current exchange specs (e.g. Lighter account-tier fee updates)
            {
                let specs = self.specs.read();
                if let (Some(ss), Some(ls)) = (
                    specs.get(&(pos.short_venue, pos.symbol.clone())),
                    specs.get(&(pos.long_venue, pos.symbol.clone())),
                ) {
                    pos.roundtrip_fee_bps = 2.0 * (ss.taker_fee_bps + ls.taker_fee_bps);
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

            // Current exit basis if closed right now: BUY short_venue @ ask, SELL long_venue @ bid (USD-normalized)
            let exit_basis_bps = {
                let books = self.books.read();
                let sb = books
                    .get(&(pos.short_venue, pos.symbol.clone()))
                    .and_then(|b| b.bbo());
                let lb = books
                    .get(&(pos.long_venue, pos.symbol.clone()))
                    .and_then(|b| b.bbo());
                match (sb, lb) {
                    (Some(s), Some(l)) if s.ask_px > 0.0 => {
                        let s_ask_usd = venue_price_to_usd(pos.short_venue, s.ask_px, usdt_usd_rate);
                        let l_bid_usd = venue_price_to_usd(pos.long_venue, l.bid_px, usdt_usd_rate);
                        (l_bid_usd / s_ask_usd - 1.0) * 1e4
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

            if let ExitDecision::Exit(reason) = evaluate_carry_exit(
                &self.cfg,
                &pos,
                now,
                live_spr,
                h24_spr,
                exit_basis_bps,
                best_alt,
                portfolio_full,
            ) {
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
                    rot_candidates.push((pos, live_spr, h24_spr, exit_basis_bps));
                } else {
                    to_exit.push((pos, reason, live_spr, h24_spr));
                }
            }
        }

        // Only perform smart_rotation if NO slot is already freeing up via prune/hard/decay exit,
        // and rotate AT MOST ONE weakest position per cycle (never close 2 positions for 1 candidate!).
        if to_prune.is_empty() && to_exit.is_empty() && !rot_candidates.is_empty() {
            rot_candidates.sort_by(|a, b| {
                let eff_a = a.1.max(a.2);
                let eff_b = b.1.max(b.2);
                eff_a
                    .partial_cmp(&eff_b)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| {
                        b.3.partial_cmp(&a.3)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
            });
            let (pos, live_spr, h24_spr, _) = rot_candidates.remove(0);
            to_exit.push((pos, "smart_rotation", live_spr, h24_spr));
        }

        if !to_prune.is_empty() {
            let mut st = self.state.lock();
            st.active_positions
                .retain(|p| !to_prune.contains(&p.symbol));
        }

        for (pos, reason, live_spr, h24_spr) in to_exit {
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
            self.close_carry_position(&pos, reason).await;
        }
    }

    /// Execute paired IOC entry: non-Lighter leg FIRST -> Lighter / second leg IMMEDIATELY for exact filled qty.
    async fn open_carry_position(&self, q: &CarryCandidateQuote) -> bool {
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
        let (Some(bbo_s), Some(bbo_l)) = (
            self.books
                .read()
                .get(&(q.short_venue, q.symbol.clone()))
                .filter(|b| b.is_fresh(self.book_stale_ms))
                .and_then(|b| b.bbo()),
            self.books
                .read()
                .get(&(q.long_venue, q.symbol.clone()))
                .filter(|b| b.is_fresh(self.book_stale_ms))
                .and_then(|b| b.bbo()),
        ) else {
            return false;
        };

        let ref_px = 0.5 * (bbo_s.mid + bbo_l.mid);
        let Some(qty) = compute_common_qty(self.cfg.position_notional_usd, ref_px, &spec_s, &spec_l)
        else {
            warn!("[CARRY] {} unable to compute valid common qty", q.symbol);
            return false;
        };

        // Leg ordering: execute slow EntropyIo (~800ms HIP-3) FIRST when involved so we never sit
        // unhedged on a fast leg waiting for EntropyIo; otherwise execute non-Lighter leg FIRST!
        let short_first = prefer_short_leg_first(q.short_venue, q.long_venue);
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
        let lim1 = match side1 {
            Side::Buy => spec1.round_price(px1_ref * (1.0 + slip), true),
            Side::Sell => spec1.round_price(px1_ref * (1.0 - slip), false),
        };

        info!(
            "[CARRY-OPEN-START] {} qty={:.6} (~${:.0}/leg) | SHORT {} / LONG {} | live={:+.1}% hist={:+.1}% basis={:+.1}bp score={:+.1}%",
            q.symbol,
            qty,
            qty * ref_px,
            q.short_venue,
            q.long_venue,
            q.live_apr_pct,
            q.hist_apr_pct,
            q.entry_basis_bps,
            q.score_apr_pct
        );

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

        if out1.filled_qty <= 1e-12 || out1.unresolved {
            warn!(
                "[CARRY-OPEN-ABORT] {} leg1 {} {} failed/unfilled (filled={:.6} unres={} err={:?})",
                q.symbol, v1, side1, out1.filled_qty, out1.unresolved, out1.err
            );
            return false;
        }

        // Immediately execute Leg 2 for exact matched qty
        let qty2 = spec2.floor_qty(out1.filled_qty);
        let lim2 = match side2 {
            Side::Buy => spec2.round_price(px2_ref * (1.0 + slip * 1.5), true),
            Side::Sell => spec2.round_price(px2_ref * (1.0 - slip * 1.5), false),
        };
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

        if out2.filled_qty <= 1e-12 {
            if out2.unresolved {
                error!(
                    "[CARRY-UNRESOLVED] {} leg2 {} {} timed out after leg1 filled {:.6} — deferring to chain reconcile!",
                    q.symbol, v2, side2, out1.filled_qty
                );
                return false;
            }
            // Safe atomic rollback of Leg 1!
            error!(
                "[CARRY-ROLLBACK] {} leg2 {} {} rejected ({:?}) — rolling back leg1 {:.6} on {}!",
                q.symbol, v2, side2, out2.err, out1.filled_qty, v1
            );
            let rb_side = side1.opposite();
            let rb_lim = match rb_side {
                Side::Buy => spec1.round_price(px1_ref * (1.0 + slip * 2.5), true),
                Side::Sell => spec1.round_price(px1_ref * (1.0 - slip * 2.5), false),
            };
            let rb = adp1
                .send_taker_ioc(TakerOrderReq {
                    symbol: q.symbol.clone(),
                    side: rb_side,
                    qty: spec1.floor_qty(out1.filled_qty),
                    limit_px: rb_lim,
                    reduce_only: true,
                    client_order_id: self.next_cloid(v1),
                    is_hedge_priority: true,
                })
                .await;
            warn!(
                "[CARRY-ROLLBACK-DONE] {} rollback {} filled={:.6} err={:?}",
                q.symbol, v1, rb.filled_qty, rb.err
            );
            self.risk.lock().pause_symbol(&q.symbol, 600);
            return false;
        }

        let matched_qty = out1.filled_qty.min(out2.filled_qty);
        let px1 = out1.avg_px.unwrap_or(px1_ref);
        let px2 = out2.avg_px.unwrap_or(px2_ref);
        let (short_px, long_px) = if short_first { (px1, px2) } else { (px2, px1) };
        let usdt_fx = *self.usdt_usd_rate.lock();
        let short_usd = venue_price_to_usd(q.short_venue, short_px, usdt_fx);
        let long_usd = venue_price_to_usd(q.long_venue, long_px, usdt_fx);
        let actual_basis_bps = (short_usd / long_usd - 1.0) * 1e4;
        let notional = matched_qty * 0.5 * (short_usd + long_usd);
        let now = now_us();

        // Record trade telemetry
        let fee1 = out1.filled_qty * venue_price_to_usd(v1, px1, usdt_fx) * (spec1.taker_fee_bps / 1e4);
        let fee2 = out2.filled_qty * venue_price_to_usd(v2, px2, usdt_fx) * (spec2.taker_fee_bps / 1e4);
        let net_entry_bps = actual_basis_bps - (spec1.taker_fee_bps + spec2.taker_fee_bps);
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
            fill_recv_to_hedge_send_ms: ((out2.send_ts_us - out1.fill_ts_us).max(0) as f64) / 1000.0,
            fill_to_hedge_ack_ms: ((out2.ack_ts_us - out1.fill_ts_us).max(0) as f64) / 1000.0,
            fill_to_hedge_done_ms: ((out2.fill_ts_us - out1.fill_ts_us).max(0) as f64) / 1000.0,
            hedge_ok: true,
            hedge_err: Some(format!("CARRY_OPEN apr={:+.1}%", q.live_apr_pct)),
        });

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
        };
        {
            let mut st = self.state.lock();
            st.active_positions.retain(|p| p.symbol != q.symbol);
            st.active_positions.push(pos);
        }
        info!(
            "[CARRY-OPEN-OK] {} qty={:.6} (${:.1}/leg) | SHORT {} @ {:.5} / LONG {} @ {:.5} | entry_basis={:+.2}bp | live_apr={:+.1}%",
            q.symbol, matched_qty, notional, q.short_venue, short_px, q.long_venue, long_px, actual_basis_bps, q.live_apr_pct
        );
        true
    }

    async fn close_carry_position(&self, pos: &CarryPosition, reason: &str) {
        let (Some(adp_s), Some(adp_l)) = (
            self.adapters.get(&pos.short_venue).cloned(),
            self.adapters.get(&pos.long_venue).cloned(),
        ) else {
            return;
        };
        let (Some(spec_s), Some(spec_l)) = (
            self.specs.read().get(&(pos.short_venue, pos.symbol.clone())).cloned(),
            self.specs.read().get(&(pos.long_venue, pos.symbol.clone())).cloned(),
        ) else {
            return;
        };
        let (Some(bbo_s), Some(bbo_l)) = (
            self.books
                .read()
                .get(&(pos.short_venue, pos.symbol.clone()))
                .and_then(|b| b.bbo()),
            self.books
                .read()
                .get(&(pos.long_venue, pos.symbol.clone()))
                .and_then(|b| b.bbo()),
        ) else {
            warn!("[CARRY-CLOSE] {} book blind — deferring exit", pos.symbol);
            return;
        };

        // Close actual live matched on-chain quantity
        let (s_live, l_live) = {
            let rm = self.risk.lock();
            (
                rm.position(pos.short_venue, &pos.symbol),
                rm.position(pos.long_venue, &pos.symbol),
            )
        };
        let target_qty = if s_live < 0.0 && l_live > 0.0 {
            s_live.abs().min(l_live.abs())
        } else {
            pos.qty
        };
        let qty = spec_s.floor_qty(target_qty).min(spec_l.floor_qty(target_qty));
        if qty <= 1e-12 {
            self.state
                .lock()
                .active_positions
                .retain(|p| p.symbol != pos.symbol);
            return;
        }

        // Close slow EntropyIo / non-Lighter leg first (reduce_only = true), then close fast partner leg
        let short_first = prefer_short_leg_first(pos.short_venue, pos.long_venue);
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

        let slip = (self.cfg.slippage_bps * 1.5) / 1e4;
        let lim1 = match side1 {
            Side::Buy => spec1.round_price(px1_ref * (1.0 + slip), true),
            Side::Sell => spec1.round_price(px1_ref * (1.0 - slip), false),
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

        if out1.filled_qty <= 1e-12 {
            warn!(
                "[CARRY-CLOSE-RETRY] {} leg1 {} {} unfilled (err={:?}) — will retry next scan",
                pos.symbol, v1, side1, out1.err
            );
            return;
        }

        let qty2 = spec2.floor_qty(out1.filled_qty);
        let lim2 = match side2 {
            Side::Buy => spec2.round_price(px2_ref * (1.0 + slip * 1.5), true),
            Side::Sell => spec2.round_price(px2_ref * (1.0 - slip * 1.5), false),
        };
        let out2 = adp2
            .send_taker_ioc(TakerOrderReq {
                symbol: pos.symbol.clone(),
                side: side2,
                qty: qty2,
                limit_px: lim2,
                reduce_only: true,
                client_order_id: self.next_cloid(v2),
                is_hedge_priority: true,
            })
            .await;

        let px1 = out1.avg_px.unwrap_or(px1_ref);
        let px2 = out2.avg_px.unwrap_or(px2_ref);
        let (short_close_px, long_close_px) = if short_first { (px1, px2) } else { (px2, px1) };
        let usdt_fx = *self.usdt_usd_rate.lock();
        let short_close_usd = venue_price_to_usd(pos.short_venue, short_close_px, usdt_fx);
        let long_close_usd = venue_price_to_usd(pos.long_venue, long_close_px, usdt_fx);
        let exit_basis_bps = (long_close_usd / short_close_usd - 1.0) * 1e4;
        let net_rt_bps = (pos.entry_basis_bps + exit_basis_bps) - pos.roundtrip_fee_bps;
        let fee1 = out1.filled_qty * venue_price_to_usd(v1, px1, usdt_fx) * (spec1.taker_fee_bps / 1e4);
        let fee2 = out2.filled_qty * venue_price_to_usd(v2, px2, usdt_fx) * (spec2.taker_fee_bps / 1e4);

        self.telemetry.record_trade(TradeLogRecord {
            ts_us: now_us(),
            symbol: pos.symbol.clone(),
            maker_venue: pos.short_venue,
            hedge_venue: pos.long_venue,
            maker_side: Side::Buy,
            hedge_side: Side::Sell,
            qty: out1.filled_qty.min(out2.filled_qty),
            maker_px: short_close_px,
            hedge_px: Some(long_close_px),
            maker_fee_usd: if short_first { fee1 } else { fee2 },
            hedge_fee_usd: if short_first { fee2 } else { fee1 },
            gross_edge_bps: Some(pos.entry_basis_bps + exit_basis_bps),
            net_edge_bps: Some(net_rt_bps),
            fill_recv_to_hedge_send_ms: ((out2.send_ts_us - out1.fill_ts_us).max(0) as f64) / 1000.0,
            fill_to_hedge_ack_ms: ((out2.ack_ts_us - out1.fill_ts_us).max(0) as f64) / 1000.0,
            fill_to_hedge_done_ms: ((out2.fill_ts_us - out1.fill_ts_us).max(0) as f64) / 1000.0,
            hedge_ok: out2.filled_qty > 1e-12,
            hedge_err: Some(format!("CARRY_CLOSE({})", reason)),
        });

        {
            let mut st = self.state.lock();
            st.active_positions.retain(|p| p.symbol != pos.symbol);
        }
        info!(
            "[CARRY-CLOSE-OK] {} reason={} qty={:.6}/{:.6} | rt_basis_net={:+.2}bp | est_funding=${:+.3}",
            pos.symbol,
            reason,
            out1.filled_qty,
            out2.filled_qty,
            net_rt_bps,
            pos.est_cum_funding_usd
        );
    }

    fn refresh_kpis_and_persist(
        &self,
        quotes: &[CarryCandidateQuote],
        now: i64,
        usdt_usd_rate: f64,
    ) {
        let (cnt, tot_ntl, w_live, w_hist, est_daily, top_log) = {
            let mut st = self.state.lock();
            st.updated_ts_us = now;
            st.enabled = self.cfg.enabled;
            st.rebalance_interval_sec = self.cfg.rebalance_interval_sec;
            st.max_active_positions = self.cfg.max_active_positions;
            st.position_notional_usd = self.cfg.position_notional_usd;
            st.usdt_usd_rate = usdt_usd_rate;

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

            st.portfolio_notional_usd = tot_ntl;
            st.weighted_live_apr_pct = w_live;
            st.weighted_hist_apr_pct = w_hist;
            st.est_daily_usd = est_daily;
            st.total_est_accrued_usd = accrued;
            st.top_candidates = quotes.iter().take(12).cloned().collect();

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
                st.active_positions.len(),
                tot_ntl,
                w_live,
                w_hist,
                est_daily,
                top_str.join(", "),
            )
        };

        self.persist_state();
        info!(
            "[CARRY-SCAN] active={}/{} notional=${:.0}/leg w_apr={:+.1}% (hist={:+.1}%) est_day=${:+.2} usdt_fx={:+.1}bp | top=[{}]",
            cnt,
            self.cfg.max_active_positions,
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

        // 4. After 9 hours (>= min_hold 8h) soft decay below 6% exits cleanly
        let t_9h = opened + 9 * 3_600_000_000;
        assert_eq!(
            evaluate_carry_exit(&cfg, &pos, t_9h, 4.0, 4.5, -5.0, None, false),
            ExitDecision::Exit("apr_decay")
        );

        // 4b. Stale zero-APR escape: MUST NOT whipsaw on single-scan dips, <24h hold, hist24 >= 12%,
        //     or hostile exit basis (< -4bp).
        let t_14h = opened + 14 * 3_600_000_000;
        let t_25h = opened + 25 * 3_600_000_000;
        let mut stale_pos = pos.clone();
        stale_pos.stale_live_streak = 6;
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
        let mut transient_pos = pos.clone();
        transient_pos.stale_live_streak = 5;
        assert_eq!(
            evaluate_carry_exit(&cfg, &transient_pos, t_25h, 0.0, 10.0, 0.2, None, true),
            ExitDecision::Hold
        );
        // Sustained collapse (>= 24h, streak >= 6, hist24 < 12%, clean exit basis >= -4bp) => EXIT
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

        let good_alt = CarryCandidateQuote {
            symbol: "INJ".into(),
            short_venue: VenueId::Arcus,
            long_venue: VenueId::LighterRh,
            live_apr_pct: 95.0,
            hist24_apr_pct: 55.0,
            hist72_apr_pct: 40.0,
            hist_apr_pct: 50.0,
            composite_apr_pct: 72.5,
            score_apr_pct: 80.0,
            entry_basis_bps: 2.0,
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
}
