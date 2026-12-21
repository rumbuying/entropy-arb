use crate::risk::RiskManager;
use arb_core::{
    now_ms, now_us, AssetClass, BboSnapshot, CarryCandidateConfig, CarryStrategyConfig, FillEvent,
    InstrumentSpec, OrderBook, OrderStatus, OrderUpdateEvent, Side, UsEquitySession, VenueId,
};
use arb_telemetry::{Telemetry, TradeLogRecord};
use arb_venues::arcus::ARCUS_REST_URL;
use arb_venues::bulk::{bulk_canonical_symbol, fetch_bulk_exchange_info, fetch_bulk_ticker};
use arb_venues::hyperliquid::HL_API_URL;
use arb_venues::lighter::{LIGHTER_MAIN_REST_URL, LIGHTER_RH_REST_URL};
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
use std::sync::atomic::{AtomicU64, Ordering};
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

/// Choose which leg should execute as passive Maker ALO (`Some(true)` = short leg, `Some(false)` = long leg),
/// optimizing for total avoided execution cost = `(taker_fee - maker_fee) + taker_vwap_impact + 0.5 * spread`.
/// This ensures thin books (e.g. PopDEX / Arcus with multi-level sweep impact) are ALWAYS the passive Maker leg
/// while deep books (e.g. Hyperliquid / Lighter) absorb the instant Taker hedge!
/// NEVER picks Lighter (`LighterMain` / `LighterRh`) so shared Lighter Nonce/RPM with `perp-vol-rs` stays clean.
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
                + 0.5 * short_spread_bps.max(0.0);
            let l_save = (long_taker_fee_bps - long_maker_fee_bps).max(0.0)
                + long_taker_impact_bps.max(0.0)
                + 0.5 * long_spread_bps.max(0.0);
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
    target_notional_for_apr(cfg, q.composite_apr_pct, q.hist_apr_pct)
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
        });
        equity_cnt += 1;
    }

    out
}

/// Boot-time multi-venue market auto-discovery across HL Main, EntropyIo, Lighter-Main, Lighter-RH,
/// Arcus, PopDEX, and Bulk (strictly skipping `excluded` & per-venue `excluded_venues`).
pub async fn discover_carry_candidates(
    cfg: &CarryStrategyConfig,
    excluded: &HashSet<String>,
    excluded_venues: &HashMap<VenueId, HashSet<String>>,
    popdex_enabled: bool,
    lighter_main_enabled: bool,
    bulk_enabled: bool,
) -> Vec<CarryCandidateConfig> {
    let http = match Client::builder()
        .timeout(Duration::from_secs(10))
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
    let f_lm = async {
        if !lighter_main_enabled {
            return None;
        }
        http.get(format!("{LIGHTER_MAIN_REST_URL}/api/v1/orderBooks"))
            .send()
            .await
            .ok()?
            .json::<Value>()
            .await
            .ok()
    };
    let f_lrh = async {
        http.get(format!("{LIGHTER_RH_REST_URL}/api/v1/orderBooks"))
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

    let (r_hl, r_io, r_lm, r_lrh, r_arc, r_pd, r_blk) =
        tokio::join!(f_hl, f_io, f_lm, f_lrh, f_arc, f_pd, f_blk);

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

    let mut hl_vol: HashMap<String, f64> = HashMap::new();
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
                        let vol = c
                            .get("dayNtlVlm")
                            .and_then(|x| x.as_str())
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or(0.0);
                        hl_vol.insert(sym, vol);
                    }
                }
            }
        }
    }

    let mut io_vol: HashMap<String, f64> = HashMap::new();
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
                        let vol = c
                            .get("dayNtlVlm")
                            .and_then(|x| x.as_str())
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or(0.0);
                        io_vol.insert(sym, vol);
                    }
                }
            }
        }
    }

    let parse_lighter = |resp: &Option<Value>| -> HashSet<String> {
        let mut set = HashSet::new();
        if let Some(obs) = resp
            .as_ref()
            .and_then(|v| v.get("order_books"))
            .and_then(|x| x.as_array())
        {
            for ob in obs {
                let active = ob.get("status").and_then(|s| s.as_str()) == Some("active");
                let is_perp = ob
                    .get("market_type")
                    .and_then(|s| s.as_str())
                    .unwrap_or("perp")
                    == "perp";
                let mid = ob.get("market_id").and_then(|x| x.as_i64()).unwrap_or(-1);
                if active && is_perp && mid >= 0 && mid != 255 {
                    if let Some(sym) = ob.get("symbol").and_then(|x| x.as_str()).and_then(clean_sym) {
                        set.insert(sym);
                    }
                }
            }
        }
        set
    };
    let lm_set = parse_lighter(&r_lm);
    let lrh_set = parse_lighter(&r_lrh);

    // Arcus: symbol -> (category, vol_24h)
    let mut arc_map: HashMap<String, (String, f64)> = HashMap::new();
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
                let vol = m
                    .get("volume24hNotional")
                    .and_then(|x| {
                        x.as_f64()
                            .or_else(|| x.as_str().and_then(|s| s.parse::<f64>().ok()))
                    })
                    .unwrap_or(0.0);
                if let Some(sym) = m.get("baseAsset").and_then(|x| x.as_str()).and_then(clean_sym) {
                    arc_map.insert(sym, (cat, vol));
                }
            }
        }
    }

    let mut pd_vol: HashMap<String, f64> = HashMap::new();
    if let Some(tickers) = r_pd {
        for t in tickers {
            let trimmed = t
                .symbol
                .trim_end_matches("USDT")
                .trim_end_matches("USDC");
            if let Some(sym) = clean_sym(trimmed) {
                pd_vol.insert(sym, t.turnover_24h);
            }
        }
    }

    let mut bulk_set: HashSet<String> = HashSet::new();
    if let Some(rows) = r_blk {
        for row in rows {
            if row.get("status").and_then(|v| v.as_str()) != Some("TRADING") {
                continue;
            }
            if let Some(native) = row.get("symbol").and_then(|v| v.as_str()) {
                let canon = bulk_canonical_symbol(native);
                if let Some(sym) = clean_sym(&canon) {
                    bulk_set.insert(sym);
                }
            }
        }
    }

    let mut all_syms: HashSet<String> = HashSet::new();
    all_syms.extend(hl_vol.keys().cloned());
    all_syms.extend(io_vol.keys().cloned());
    all_syms.extend(arc_map.keys().cloned());
    all_syms.extend(pd_vol.keys().cloned());
    all_syms.extend(bulk_set.iter().cloned());

    let min_vol = cfg.auto_discover_min_24h_vol_usd.max(0.0);
    let mut disc_crypto: Vec<(String, Vec<VenueId>, f64)> = Vec::new();
    let mut disc_equity: Vec<(String, Vec<VenueId>, f64)> = Vec::new();

    for sym in all_syms {
        if excluded.contains(&sym) {
            continue;
        }
        let arc_cat = arc_map.get(&sym).map(|(c, _)| c.as_str());
        // Skip commodities & indices (keep strictly Crypto and US Equities)
        if matches!(arc_cat, Some("COMMODITIES") | Some("INDICES") | Some("FOREX")) {
            continue;
        }

        let is_equity = io_vol.contains_key(&sym)
            || (arc_cat == Some("EQUITIES") && !hl_vol.contains_key(&sym));
        let is_crypto = !is_equity && hl_vol.contains_key(&sym);

        if !is_crypto && !is_equity {
            continue;
        }

        let mut venues = Vec::new();
        if is_crypto && hl_vol.contains_key(&sym) {
            venues.push(VenueId::HlMain);
        }
        if is_equity && io_vol.contains_key(&sym) {
            venues.push(VenueId::EntropyIo);
        }
        if lm_set.contains(&sym) {
            venues.push(VenueId::LighterMain);
        }
        if lrh_set.contains(&sym) {
            venues.push(VenueId::LighterRh);
        }
        if arc_map.contains_key(&sym) {
            venues.push(VenueId::Arcus);
        }
        if pd_vol.contains_key(&sym) {
            venues.push(VenueId::PopDex);
        }
        if bulk_set.contains(&sym) {
            venues.push(VenueId::Bulk);
        }

        venues.retain(|v| {
            !excluded_venues
                .get(v)
                .map(|set| set.contains(&sym))
                .unwrap_or(false)
        });

        if !has_valid_venue_pair(&venues) {
            continue;
        }

        let vol_score = if is_crypto {
            let hv = hl_vol.get(&sym).copied().unwrap_or(0.0);
            if hv < min_vol {
                continue;
            }
            hv
        } else {
            let iv = io_vol.get(&sym).copied().unwrap_or(0.0);
            let av = arc_map.get(&sym).map(|x| x.1).unwrap_or(0.0);
            let pv = pd_vol.get(&sym).copied().unwrap_or(0.0);
            let best_v = iv.max(av).max(pv);
            if best_v < min_vol {
                continue;
            }
            best_v
        };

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
    /// Last execution timestamp (open, top-up, or delta-heal) in epoch us; guards Delta-Heal grace window.
    #[serde(default)]
    pub last_trade_ts_us: i64,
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

/// Execution-aware scoring function supporting L2 VWAP impact-aware Maker leg selection
/// and two-sided extreme bleeding-leg risk discounting.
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
    // P1-1 Two-sided extreme funding risk discount:
    // If our own paying leg bleeds > 40% APR (e.g. short PopDEX at -70% relying on HL at -165% to stay even more extreme),
    // convergence can invert the spread rapidly! Discount ranking score to 0.65x and cap payback at 12h.
    let bleeding_leg_apr = (-short_f.live_apr_pct)
        .max(0.0)
        .max(long_f.live_apr_pct.max(0.0));
    let two_sided_extreme = bleeding_leg_apr > 40.0;
    let raw_score_apr = composite_apr - net_7d_drag_apr;
    let score_apr = if two_sided_extreme && raw_score_apr > 0.0 {
        raw_score_apr * 0.65
    } else {
        raw_score_apr
    };
    let eff_max_payback_h = if two_sided_extreme {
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
    let eff_max_adverse_basis_bps =
        effective_max_entry_adverse_basis_bps(cfg, roundtrip_fee_bps, hist_apr);

    let min_vol_usd = match (short_f.vol_24h_usd, long_f.vol_24h_usd) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };

    let target_notional_usd = target_notional_for_apr(cfg, composite_apr, hist_apr);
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

    let mut reason = "ok".to_string();
    let mut eligible = true;

    if !basis_hybrid_ok && live_apr < cfg.min_entry_apr_pct {
        eligible = false;
        reason = format!("live_apr<{:.0}%", cfg.min_entry_apr_pct);
    } else if !basis_hybrid_ok && hist_apr < cfg.min_hist_apr_pct {
        eligible = false;
        reason = format!("hist_apr<{:.0}%", cfg.min_hist_apr_pct);
    } else if entry_basis_bps < -eff_max_adverse_basis_bps - 1e-6 {
        eligible = false;
        let disp = if eff_max_adverse_basis_bps <= 1e-6 {
            0.0
        } else {
            -eff_max_adverse_basis_bps
        };
        reason = format!("basis<{:.1}bp", disp);
    } else if !basis_hybrid_ok
        && roundtrip_fee_bps > MAX_DEFAULT_RT_FEE_BPS
        && entry_basis_bps < HIGH_FEE_MIN_ENTRY_BASIS_BPS
        && hist24 < HIGH_FEE_MIN_HIST24_APR
    {
        eligible = false;
        reason = format!("high_fee({:.1}bp)", roundtrip_fee_bps);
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
/// Returns `true` for emergency safety/inversion exit reasons that MUST execute immediately via Taker IOC.
#[inline]
pub fn is_emergency_exit_reason(reason: &str) -> bool {
    matches!(
        reason,
        "funding_flip"
            | "short_squeeze_guard"
            | "long_crash_guard"
            | "liq_distance_guard"
            | "low_venue_margin_guard"
    )
}

/// Soft exits (`apr_decay`, `apr_decay_live`, `smart_rotation`, `basis_take_profit`) must NEVER
/// fallback to dual-Taker IOC after a Maker timeout — dumping thin books at -20..-35bp destroys
/// weeks of accrued carry! Only genuine emergency exits may fallback to dual-Taker IOC.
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

    // P1-2 Top-of-hour funding harvest lock: within :50-:59 right before hourly funding settlement,
    // defer non-emergency soft exits when live funding is positive so we collect the imminent payout!
    if live_spread_apr > 0.0 && is_top_of_hour_funding_window(now_us_val) {
        return ExitDecision::Hold;
    }

    // 2. Basis windfall take-profit when funding has softened below 12% APR
    let net_basis_pnl_bps = (pos.entry_basis_bps + exit_basis_bps) - pos.roundtrip_fee_bps;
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

    // 3. Soft decay exit: respects minimum hold period AND refuses to lock in a net loss
    //    (< -2bp total_exit_net_bps) or dump into a hostile exit basis (< -6bp) while funding is
    //    NOT meaningfully inverted (>= -5% APR, capped at 72h so zombie capital is eventually freed).
    if held_hours >= cfg.min_hold_hours
        && live_spread_apr < cfg.exit_apr_pct
        && hist24_spread_apr < cfg.exit_apr_pct
    {
        let loss_guard_block = live_spread_apr >= -5.0
            && (total_exit_net_bps < -2.0 || exit_basis_bps < -6.0)
            && held_hours < 72.0;
        if !loss_guard_block {
            return ExitDecision::Exit("apr_decay");
        }
    }

    // 3b. Stale zero-APR escape: ONLY after >= 24h hold, when 24h history has also cooled (< 12%),
    //     live spread has stayed collapsed (< 3% APR) for >= 6 consecutive scans (30 min),
    //     exit basis is clean (>= -4bp) or round-trip net basis is near breakeven (>= -2bp),
    //     AND closing will NOT lock in a net loss (< -2bp total_exit_net_bps) while funding
    //     is still non-inverted (>= -5% APR, capped at 72h so dead capital isn't trapped forever).
    let stale_live_hours = (cfg.min_hold_hours * 3.0).max(STALE_LIVE_MIN_HOURS);
    let stale_live_apr = (cfg.exit_apr_pct * 0.5).min(3.0);
    if held_hours >= stale_live_hours
        && live_spread_apr < stale_live_apr
        && hist24_spread_apr < STALE_LIVE_MAX_HIST24_APR
        && pos.stale_live_streak >= STALE_LIVE_REQUIRED_STREAK
        && (exit_basis_bps >= STALE_LIVE_MIN_EXIT_BASIS_BPS
            || net_basis_pnl_bps >= STALE_LIVE_MIN_NET_BASIS_BPS)
    {
        let deep_loss_block =
            live_spread_apr >= -5.0 && total_exit_net_bps < -2.0 && held_hours < 72.0;
        if !deep_loss_block {
            return ExitDecision::Exit("apr_decay_live");
        }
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

/// Dynamic adverse entry-basis ceiling (bps): defaults to `cfg.max_entry_adverse_basis_bps` (0.0bp in Plan 1),
/// with a small `-1.5bp` carve-out exclusively for ultra-low-fee (`<= 5.0bp` RT) + durable high-APR (`>= 50%` hist)
/// pairs like `ANT (Arcus/Bulk)` that pay back in ~6h.
pub fn effective_max_entry_adverse_basis_bps(
    cfg: &CarryStrategyConfig,
    roundtrip_fee_bps: f64,
    hist_apr_pct: f64,
) -> f64 {
    let base = cfg.max_entry_adverse_basis_bps.max(0.0);
    if roundtrip_fee_bps <= 5.0 && hist_apr_pct >= 50.0 {
        base.max(1.5)
    } else {
        base
    }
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
    /// Soft-exit Close (`apr_decay`, `apr_decay_live`, `smart_rotation`, `basis_take_profit`):
    /// enforce `close_basis >= min_close_basis_bps - extra_buf` AND `< 2.5bp` drift vs anchor.
    SoftClose { min_close_basis_bps: f64 },
    /// Emergency / Flip exit: no basis floor.
    Unrestricted,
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
        MakerBasisGuard::SoftClose { min_close_basis_bps } => {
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
/// and steps deeper passively whenever needed to lock in at least `target_entry_basis_bps` (falling back to
/// `min_entry_basis_bps` if the +1bp target would sit > 3.5bp behind BBO). Returns `None` if even the minimum
/// basis would sit > 6.0bp behind BBO (avoiding a hopeless 55s wait).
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
    let MakerBasisGuard::Open {
        min_entry_basis_bps,
        target_entry_basis_bps,
    } = guard
    else {
        return Some(passive_px);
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
            // Sell Maker on short leg: s_usd >= l_usd * (1 + bps/1e4) -> round UP (more passive)
            Side::Sell => {
                let req_raw = usd_to_v1(hedge_usd * (1.0 + desired_bps / 1e4));
                passive_px.max(spec1.round_price(req_raw, true))
            }
            // Buy Maker on long leg: l_usd <= s_usd / (1 + bps/1e4) -> round DOWN (more passive)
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

    // Aim for target (+1bp) if within 3.5bp behind BBO; else fall back to min floor (0bp / -1.5bp) if within 6.0bp.
    let target_px = price_for_basis(target_entry_basis_bps.max(min_entry_basis_bps));
    if behind_bbo_bps(target_px) <= 3.5 {
        return Some(target_px);
    }
    let floor_px = price_for_basis(min_entry_basis_bps);
    if behind_bbo_bps(floor_px) <= 6.0 {
        return Some(floor_px);
    }
    None
}

/// Minimum acceptable close basis (bps) during a 55s soft-exit Maker close so resting orders
/// never get sniped into a net loss or violate `basis_take_profit`.
pub fn soft_close_min_basis_bps(
    cfg: &CarryStrategyConfig,
    pos: &CarryPosition,
    reason: &str,
    held_hours: f64,
    est_cum_funding_bps: f64,
) -> f64 {
    if reason == "basis_take_profit" {
        return (cfg.take_profit_basis_bps - 3.0) + pos.roundtrip_fee_bps - pos.entry_basis_bps;
    }
    if reason == "smart_rotation" {
        let breakeven_basis = pos.roundtrip_fee_bps - pos.entry_basis_bps - est_cum_funding_bps;
        return breakeven_basis.max(SMART_ROT_MIN_EXIT_BASIS_BPS - 1.0);
    }
    // apr_decay / apr_decay_live: keep net exit >= -2bp and exit basis >= -6bp while non-inverted & < 72h
    if pos.last_live_apr_pct >= -5.0 && held_hours < 72.0 {
        let net_floor_basis = -2.0 + pos.roundtrip_fee_bps - pos.entry_basis_bps - est_cum_funding_bps;
        net_floor_basis.max(-6.0)
    } else {
        // Stale >= 72h or inverted: allow wider floor while still keeping 4bp anchor anti-snipe active!
        -25.0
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

/// Mode A — 24/7 Cross-Venue Funding-Rate + Basis Carry Allocator.
pub struct FundingCarryEngine {
    cfg: CarryStrategyConfig,
    book_stale_ms: i64,
    shadow_mode: bool,
    state_path: String,
    arcus_history_path: String,
    bulk_history_path: String,
    candidate_symbols: HashSet<String>,
    equity_symbols: HashSet<String>,
    excluded_symbols: HashSet<String>,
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
    cloid_seq: AtomicU64,
    active_maker: Mutex<Option<ActiveCarryMaker>>,
    mismatch_streaks: Mutex<HashMap<String, (bool, u32)>>,
    shutdown_rx: Mutex<Option<watch::Receiver<bool>>>,
}

impl FundingCarryEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cfg: CarryStrategyConfig,
        book_stale_ms: i64,
        shadow_mode: bool,
        log_dir: &str,
        excluded_symbols: HashSet<String>,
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
        Arc::new(Self {
            cfg,
            book_stale_ms,
            shadow_mode,
            state_path,
            arcus_history_path,
            bulk_history_path,
            candidate_symbols,
            equity_symbols,
            excluded_symbols,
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
            cloid_seq: AtomicU64::new((now_us().max(1) as u64) & 0xFFFF_FFFF_FFFF),
            active_maker: Mutex::new(None),
            mismatch_streaks: Mutex::new(HashMap::new()),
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

        // Load Arcus & Bulk rolling funding histories from dedicated compact files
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
        let (arc_hist, blk_hist) = {
            let st = self.state.lock();
            (st.arcus_history.clone(), st.bulk_history.clone())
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
        *self.shutdown_rx.lock() = Some(shutdown.clone());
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
            let (s_liq, l_liq, s_free, l_free, s_free_usd, l_free_usd, s_pos, l_pos, s_sync_us, l_sync_us) = {
                let rm = self.risk.lock();
                (
                    rm.liq_price(pos.short_venue, &pos.symbol),
                    rm.liq_price(pos.long_venue, &pos.symbol),
                    rm.effective_free_margin_ratio(pos.short_venue),
                    rm.effective_free_margin_ratio(pos.long_venue),
                    rm.effective_free_collateral(pos.short_venue),
                    rm.effective_free_collateral(pos.long_venue),
                    rm.position(pos.short_venue, &pos.symbol),
                    rm.position(pos.long_venue, &pos.symbol),
                    rm.accounts.get(&pos.short_venue).map(|a| a.last_sync_us).unwrap_or(0),
                    rm.accounts.get(&pos.long_venue).map(|a| a.last_sync_us).unwrap_or(0),
                )
            };

            let (dec, snap) = evaluate_single_leg_safety_with_collateral(
                &self.cfg, &pos, s_mark, l_mark, s_liq, l_liq, s_free, l_free, s_free_usd, l_free_usd,
            );
            telemetry_updates.push((pos.symbol.clone(), snap));

            // P0-2 Carry Delta-Mismatch Auto-Healer:
            // Strictly requires:
            //   1) >= 90s grace after last open / top-up / heal (`last_trade_ts_us`)
            //   2) No in-flight Maker execution on this symbol
            //   3) BOTH venues completed a fresh REST reconcile >= 5s AFTER `last_trade_ts_us`
            //   4) 3 consecutive 15s checks (45s) in the SAME mismatch direction (prevents reconcile-stagger ping-pong!)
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
            } else if matches!(dec, ExitDecision::Hold) {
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
                                    warn!(
                                        "[CARRY-DELTA-HEAL-DONE] {} {} filled={:.6}/{:.6} err={:?}",
                                        pos.symbol, trim_v, res.filled_qty, tq, res.err
                                    );
                                    // Record fresh trade timestamp & trimmed qty so next reconcile never ping-pongs!
                                    let heal_ts = now_us();
                                    let trimmed_matched = s_open.min(l_open);
                                    {
                                        let mut st = self.state.lock();
                                        if let Some(p) = st.active_positions.iter_mut().find(|x| x.symbol == pos.symbol) {
                                            p.last_trade_ts_us = heal_ts;
                                            if res.filled_qty > 1e-12 && trimmed_matched > 1e-12 {
                                                p.qty = trimmed_matched;
                                                p.notional_usd = trimmed_matched * mid;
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
            self.telemetry.notify_telegram_key(
                "arb.carry_safety_exit",
                format!(
                    "[CARRY-SAFETY-EXIT] {} reason={} short_move={:+.1}% liq_dist={:?}%",
                    pos.symbol, reason, snap.short_move_pct, snap.min_liq_dist_pct
                ),
            );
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
        // Rank candidates with dynamic capital-pool balance bonus (favouring idle pools over congested ones)
        let pool_free_map: HashMap<VenueId, f64> = {
            let rm = self.risk.lock();
            [
                VenueId::HlMain,
                VenueId::EntropyIo,
                VenueId::Arcus,
                VenueId::LighterMain,
                VenueId::LighterRh,
                VenueId::PopDex,
                VenueId::Bulk,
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
            action_quotes.sort_by(|a, b| {
                b.eligible
                    .cmp(&a.eligible)
                    .then_with(|| {
                        eff_rank_score(b)
                            .partial_cmp(&eff_rank_score(a))
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
            });

            let mut opened_this_cycle = 0usize;
            for q in &action_quotes {
                if !q.eligible || self.is_shutdown() {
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
                    let (cr, eq) = self.slot_counts(&st.active_positions);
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
                let gate = {
                    let rm = self.risk.lock();
                    match rm.can_open_carry(
                        q.short_venue,
                        q.long_venue,
                        &q.symbol,
                        target_notional,
                        lighter_rpm_ok,
                    ) {
                        Ok(()) => Ok(()),
                        Err(why @ ("low_free_collateral" | "low_post_open_free_margin"))
                            if self.cfg.min_scaled_notional_usd > 0.0 =>
                        {
                            let scaled = rm.max_safe_carry_notional(
                                q.short_venue,
                                q.long_venue,
                                target_notional,
                                self.cfg.min_scaled_notional_usd,
                            );
                            if scaled >= self.cfg.min_scaled_notional_usd {
                                target_notional = scaled;
                                rm.can_open_carry(
                                    q.short_venue,
                                    q.long_venue,
                                    &q.symbol,
                                    target_notional,
                                    lighter_rpm_ok,
                                )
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

                // Space sequential entries cleanly to respect HL / Arcus 1/10s drip pools
                if opened_this_cycle > 0 && self.cfg.entry_spacing_sec > 0 {
                    tokio::time::sleep(Duration::from_secs(self.cfg.entry_spacing_sec)).await;
                }

                if self.open_carry_position(q, target_notional).await {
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
        let need_blk = self.adapters.contains_key(&VenueId::Bulk);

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

        let (r_hl, r_io, r_lrh, r_lm, r_arc, r_pd, r_blk) =
            tokio::join!(f_hl, f_io, f_lrh, f_lm, f_arc, f_pd, f_blk);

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

        out
    }

    async fn enrich_with_history(
        &self,
        mut map: HashMap<(VenueId, String), VenueFundingData>,
        needed: &HashSet<(VenueId, String)>,
        now: i64,
    ) -> HashMap<(VenueId, String), VenueFundingData> {
        // First apply Arcus & Bulk persisted rolling histories
        {
            let now_s = now / 1_000_000;
            let st = self.state.lock();
            for ((v, sym), data) in map.iter_mut() {
                let hist_opt = match *v {
                    VenueId::Arcus => st.arcus_history.get(sym),
                    VenueId::Bulk => st.bulk_history.get(sym),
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

        // Fetch HL Main, EntropyIo, Lighter, and PopDEX 72h histories if stale/missing in cache
        let mut to_fetch = Vec::new();
        {
            let cache = self.hist_cache.lock();
            for key in needed {
                if matches!(key.0, VenueId::Arcus | VenueId::Bulk) {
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
        let specs = self.specs.read();
        let ss = specs.get(&(sv, symbol.to_string()))?;
        let ls = specs.get(&(lv, symbol.to_string()))?;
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
        let est_ntl = target_notional_for_apr(
            &self.cfg,
            0.5 * ((sf.live_apr_pct - lf.live_apr_pct)
                + (0.65 * (sf.avg24_apr_pct - lf.avg24_apr_pct)
                    + 0.35 * (sf.avg72_apr_pct - lf.avg72_apr_pct))),
            0.65 * (sf.avg24_apr_pct - lf.avg24_apr_pct)
                + 0.35 * (sf.avg72_apr_pct - lf.avg72_apr_pct),
        );
        let (s_vwap_raw, s_impact_bps) = sb
            .estimate_taker_vwap(Side::Sell, est_ntl)
            .unwrap_or((sbbo.bid_px, 25.0));
        let (l_vwap_raw, l_impact_bps) = lb
            .estimate_taker_vwap(Side::Buy, est_ntl)
            .unwrap_or((lbbo.ask_px, 25.0));

        let short_bid_usd = venue_price_to_usd(sv, s_vwap_raw, usdt_usd_rate);
        let short_ask_usd = venue_price_to_usd(sv, sbbo.ask_px, usdt_usd_rate);
        let long_bid_usd = venue_price_to_usd(lv, lbbo.bid_px, usdt_usd_rate);
        let long_ask_usd = venue_price_to_usd(lv, l_vwap_raw, usdt_usd_rate);
        let mut q = score_carry_pair_with_exec_and_impact(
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
            ss.maker_fee_bps,
            ss.taker_fee_bps,
            ls.maker_fee_bps,
            ls.taker_fee_bps,
            s_impact_bps,
            l_impact_bps,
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

    fn best_pair_for_candidate(
        &self,
        cand: &CarryCandidateConfig,
        funding: &HashMap<(VenueId, String), VenueFundingData>,
        usdt_usd_rate: f64,
    ) -> Option<CarryCandidateQuote> {
        let mut best: Option<CarryCandidateQuote> = None;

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
        let (crypto_cnt, equity_cnt) = self.slot_counts(&active_snapshot);
        let best_alt_any = quotes
            .iter()
            .find(|q| q.eligible && !held_syms.contains(&q.symbol));
        let best_alt_crypto = quotes.iter().find(|q| {
            q.eligible && q.asset_class == AssetClass::Crypto && !held_syms.contains(&q.symbol)
        });
        let best_alt_equity = quotes.iter().find(|q| {
            q.eligible && q.asset_class == AssetClass::UsEquity && !held_syms.contains(&q.symbol)
        });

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
            let exit_basis_bps = {
                let books = self.books.read();
                let specs = self.specs.read();
                let sb_opt = books.get(&(pos.short_venue, pos.symbol.clone()));
                let lb_opt = books.get(&(pos.long_venue, pos.symbol.clone()));
                let ss_opt = specs.get(&(pos.short_venue, pos.symbol.clone()));
                let ls_opt = specs.get(&(pos.long_venue, pos.symbol.clone()));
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
            let (pos_best_alt, pos_pool_full) = if self.cfg.max_equity_positions > 0 {
                if is_eq {
                    (best_alt_equity, equity_cnt >= self.cfg.max_equity_positions)
                } else {
                    (best_alt_crypto, crypto_cnt >= self.cfg.max_active_positions)
                }
            } else {
                (best_alt_any, crypto_cnt + equity_cnt >= self.cfg.max_active_positions)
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

    /// Low-frequency passive ALO Maker execution on a non-Lighter leg (`Arcus`, `PopDex`, `HlMain`, `EntropyIo`).
    /// Never runs on Lighter so shared Lighter Nonce/RPM with `perp-vol-rs` is completely untouched.
    /// Returns `Some((filled_qty, vwap_px, last_fill_ts_us))` if any fill occurred; `None` if cancelled flat.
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
        basis_guard: MakerBasisGuard,
        usdt_fx: f64,
    ) -> Option<(f64, f64, i64)> {
        let wait_secs = self.cfg.maker_wait_secs.clamp(5, 90);
        let requote_secs = self.cfg.maker_requote_interval_secs.clamp(3, 30);
        let deadline = Instant::now() + Duration::from_secs(wait_secs);

        let mut total_filled = 0.0f64;
        let mut px_notional = 0.0f64;
        let mut last_fill_ts = now_us();
        let mut seen_tids: HashSet<String> = HashSet::new();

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

        let max_attempts = (wait_secs / requote_secs).max(1) + 2;
        for _attempt in 0..max_attempts {
            if Instant::now() >= deadline || self.is_shutdown() {
                break;
            }
            let (quote_px, initial_basis_opt) = {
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
                (qpx, calc_live_basis_bps(qpx, b2_book))
            };

            let cloid = self.next_cloid(v1);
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
                    return Some((total_filled, px_notional / total_filled, last_fill_ts));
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

            // If already filled during placement ACK, cancel any residual and return immediately!
            if total_filled > 1e-12 {
                if total_filled < qty * 0.995 {
                    let _ = adp1.cancel_order(symbol, &oid, &cloid).await;
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    drain_fills(
                        &mut fill_rx,
                        &mut total_filled,
                        &mut px_notional,
                        &mut last_fill_ts,
                        &mut seen_tids,
                    );
                }
                self.active_maker.lock().take();
                return Some((total_filled, px_notional / total_filled, last_fill_ts));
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
                        // Drain any remaining fills already queued from the same WS frame BEFORE deciding
                        // whether the order is still partial — avoids a wasted 200ms sleep on multi-fill sweeps!
                        drain_fills(&mut fill_rx, &mut total_filled, &mut px_notional, &mut last_fill_ts, &mut seen_tids);
                        if total_filled > 1e-12 {
                            // Brief 200ms coalesce window ONLY if genuinely partial after draining queued fills
                            if total_filled < qty * 0.995 {
                                tokio::time::sleep(Duration::from_millis(200)).await;
                                drain_fills(&mut fill_rx, &mut total_filled, &mut px_notional, &mut last_fill_ts, &mut seen_tids);
                            }
                            if total_filled < qty * 0.995 {
                                let _ = adp1.cancel_order(symbol, &oid, &cloid).await;
                                tokio::time::sleep(Duration::from_millis(350)).await;
                                drain_fills(&mut fill_rx, &mut total_filled, &mut px_notional, &mut last_fill_ts, &mut seen_tids);
                            }
                            self.active_maker.lock().take();
                            return Some((total_filled, px_notional / total_filled, last_fill_ts));
                        }
                    }
                    Ok(()) = status_rx.changed() => {
                        let st = *status_rx.borrow();
                        if matches!(st, Some(OrderStatus::Canceled | OrderStatus::Rejected | OrderStatus::Filled)) {
                            drain_fills(&mut fill_rx, &mut total_filled, &mut px_notional, &mut last_fill_ts, &mut seen_tids);
                            if total_filled < qty * 0.995 {
                                tokio::time::sleep(Duration::from_millis(150)).await;
                                drain_fills(&mut fill_rx, &mut total_filled, &mut px_notional, &mut last_fill_ts, &mut seen_tids);
                            }
                            self.active_maker.lock().take();
                            if total_filled > 1e-12 {
                                return Some((total_filled, px_notional / total_filled, last_fill_ts));
                            }
                            need_requote = st != Some(OrderStatus::Filled);
                            break;
                        }
                    }
                    _ = tick.tick() => {
                        let stop_now = self.is_shutdown() || Instant::now() >= deadline;
                        let mut adverse_abort = false;
                        let mut drift_requote = false;
                        if !stop_now {
                            let books = self.books.read();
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

                        if stop_now || adverse_abort || drift_requote {
                            let _ = adp1.cancel_order(symbol, &oid, &cloid).await;
                            tokio::time::sleep(Duration::from_millis(350)).await;
                            drain_fills(&mut fill_rx, &mut total_filled, &mut px_notional, &mut last_fill_ts, &mut seen_tids);
                            self.active_maker.lock().take();
                            if total_filled > 1e-12 {
                                return Some((total_filled, px_notional / total_filled, last_fill_ts));
                            }
                            if drift_requote && !stop_now && !adverse_abort {
                                need_requote = true;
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
            Some((total_filled, px_notional / total_filled, last_fill_ts))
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

        let open_min_basis =
            -effective_max_entry_adverse_basis_bps(&self.cfg, q.roundtrip_fee_bps, q.hist_apr_pct);
        let open_target_basis = (open_min_basis + 1.0).min(1.0);
        let (filled1, px1, fill_ts1, leg1_was_maker) = if use_maker {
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
                    MakerBasisGuard::Open {
                        min_entry_basis_bps: open_min_basis,
                        target_entry_basis_bps: open_target_basis,
                    },
                    usdt_fx,
                )
                .await
            {
                Some((fq, avg_px, fts)) => (fq, avg_px, fts, true),
                None => {
                    // Positive-basis windfall fallback: if live crossing basis STILL exceeds full
                    // dual-Taker round-trip fees + configured buffer (e.g. +23bp vs 9bp fee) with
                    // tight spreads & ample depth, capture it via Taker IOC instead of letting it escape!
                    let fallback_ok = if !self.is_shutdown()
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
                        )
                    } else {
                        info!(
                            "[CARRY-MAKER-OPEN-SKIP] {} leg1 {} {} unfilled within {}s — skipping cleanly (0 fee)",
                            q.symbol, v1, side1, self.cfg.maker_wait_secs
                        );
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
            )
        };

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
        let hedge_too_small =
            qty2 < spec2.min_base || qty2 * px2_live < spec2.min_notional.max(10.0);
        if hedge_too_small {
            warn!(
                "[CARRY-OPEN-DUST-ROLLBACK] {} leg1 filled {:.6} below {} min_notional/min_base — rolling back",
                q.symbol, filled1, v2
            );
            let rb_side = side1.opposite();
            let rb_lim = match rb_side {
                Side::Buy => spec1.round_price(px1 * (1.0 + slip * 2.5), true),
                Side::Sell => spec1.round_price(px1 * (1.0 - slip * 2.5), false),
            };
            let _ = adp1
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
            return false;
        }

        // Proactively refresh Lighter nonce (~15ms read-only GET) before firing hedge so shared-key
        // writes by co-located perp-vol-rs never trigger a ~390ms `21104 invalid nonce` retry stall!
        if is_lighter_venue(v2) {
            adp2.sync_nonce_before_hedge().await;
        }

        // Immediately execute Leg 2 for exact matched qty
        let lim2 = match side2 {
            Side::Buy => spec2.round_price(px2_live * (1.0 + slip * 1.5), true),
            Side::Sell => spec2.round_price(px2_live * (1.0 - slip * 1.5), false),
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
        if rem_unhedged >= spec2.min_base && rem_unhedged * px2_live >= spec2.min_notional.max(10.0) {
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
            if out2_r.filled_qty > 1e-12 {
                total_filled2 += out2_r.filled_qty;
                px2_ntl += out2_r.filled_qty * out2_r.avg_px.unwrap_or(px2_retry);
                fill_ts2 = out2_r.fill_ts_us.max(fill_ts2);
                ack_ts2 = out2_r.ack_ts_us.max(ack_ts2);
            }
            let still_excess = (filled1 - total_filled2).max(0.0);
            if still_excess >= spec1.min_base && still_excess * px1 >= spec1.min_notional.max(10.0) {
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
                eff_filled1 = (filled1 - rb.filled_qty).max(total_filled2);
            }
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

        let is_topup = {
            let mut st = self.state.lock();
            if let Some(old) = st.active_positions.iter_mut().find(|p| {
                p.symbol == q.symbol
                    && p.short_venue == q.short_venue
                    && p.long_venue == q.long_venue
            }) {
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
                }
                true
            } else {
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
                    last_trade_ts_us: now,
                };
                st.active_positions.retain(|p| p.symbol != q.symbol);
                st.active_positions.push(pos);
                false
            }
        };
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
        let (bbo_s, bbo_l, s_close_impact, l_close_impact) = {
            let books = self.books.read();
            let (Some(sb), Some(lb)) = (
                books.get(&(pos.short_venue, pos.symbol.clone())),
                books.get(&(pos.long_venue, pos.symbol.clone())),
            ) else {
                warn!("[CARRY-CLOSE] {} book blind — deferring exit", pos.symbol);
                return;
            };
            let (Some(bs), Some(bl)) = (sb.bbo(), lb.bbo()) else {
                warn!("[CARRY-CLOSE] {} book blind — deferring exit", pos.symbol);
                return;
            };
            let est_ntl = pos.notional_usd.max(50.0);
            // Closing short = Buy asks; closing long = Sell bids
            let si = sb
                .estimate_taker_vwap(Side::Buy, est_ntl)
                .map(|(_, imp)| imp)
                .unwrap_or(25.0);
            let li = lb
                .estimate_taker_vwap(Side::Sell, est_ntl)
                .map(|(_, imp)| imp)
                .unwrap_or(25.0);
            (bs, bl, si, li)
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
        // immediately flatten that orphaned leg directly with reduce_only=true instead of deadlocking on the flat leg!
        if s_has_pos != l_has_pos {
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
                }
            } else {
                self.state
                    .lock()
                    .active_positions
                    .retain(|p| p.symbol != pos.symbol);
            }
            return;
        }

        let target_qty = if s_has_pos && l_has_pos {
            s_open.min(l_open)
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

        let slip = (self.cfg.slippage_bps * 1.5) / 1e4;
        let usdt_fx_start = *self.usdt_usd_rate.lock();

        let close_basis_guard = if allow_taker_fallback_on_close(reason, self.cfg.maker_fallback_to_taker_on_close) {
            MakerBasisGuard::Unrestricted
        } else {
            let held_hours = ((now_us() - pos.opened_ts_us).max(0) as f64) / 3_600_000_000.0;
            let est_fund_bps = if pos.notional_usd > 1e-6 {
                pos.est_cum_funding_usd / pos.notional_usd * 1e4
            } else {
                0.0
            };
            let min_close = soft_close_min_basis_bps(&self.cfg, pos, reason, held_hours, est_fund_bps);
            MakerBasisGuard::SoftClose {
                min_close_basis_bps: min_close,
            }
        };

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
                close_basis_guard,
                usdt_fx_start,
            )
            .await
        } else {
            None
        };

        let (filled1, px1, fill_ts1, leg1_was_maker) = match maker_res {
            Some((fq, avg_px, fts)) => (fq, avg_px, fts, true),
            None => {
                if maker_choice.is_some()
                    && !allow_taker_fallback_on_close(reason, self.cfg.maker_fallback_to_taker_on_close)
                {
                    info!(
                        "[CARRY-MAKER-CLOSE-RETRY] {} reason={} leg1 {} unfilled on Maker (soft exit never dumps dual-Taker) — will retry next scan",
                        pos.symbol, reason, v1
                    );
                    return;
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
                if out1.filled_qty <= 1e-12 {
                    warn!(
                        "[CARRY-CLOSE-RETRY] {} leg1 {} {} unfilled (err={:?}) — will retry next scan",
                        pos.symbol, v1, side1, out1.err
                    );
                    return;
                }
                (
                    out1.filled_qty,
                    out1.avg_px.unwrap_or(px1_live),
                    out1.fill_ts_us,
                    false,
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

        let closed_matched = filled1.min(total_filled2);
        let closed_frac = (closed_matched / qty.max(1e-12)).clamp(0.0, 1.0);
        let closed_notional_usd = closed_matched * 0.5 * (short_close_usd + long_close_usd);
        let realized_basis_net_usd = closed_notional_usd * (net_rt_bps / 1e4);
        let realized_funding_usd = pos.est_cum_funding_usd * closed_frac;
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
            hedge_ok: total_filled2 > 1e-12,
            hedge_err: Some(format!(
                "CARRY_CLOSE({}:{})",
                reason,
                if leg1_was_maker { "maker" } else { "taker" }
            )),
            realized_pnl_usd: Some(realized_pnl_usd),
            realized_funding_usd: Some(realized_funding_usd),
            realized_basis_net_usd: Some(realized_basis_net_usd),
        });

        // If a partial Maker close or Leg-2 shortfall left inventory behind, keep tracking so orphan-leg / delta-heal cleans it!
        let rem_qty = (qty - closed_matched).max(0.0);
        let min_track = spec1.min_base.max(spec2.min_base) * 1.5;
        let rem_notional = rem_qty * 0.5 * (short_close_usd + long_close_usd);
        {
            let mut st = self.state.lock();
            if rem_qty > min_track && rem_notional >= 15.0 {
                if let Some(p) = st.active_positions.iter_mut().find(|p| p.symbol == pos.symbol) {
                    let frac = (rem_qty / qty.max(1e-12)).clamp(0.0, 1.0);
                    p.qty = rem_qty;
                    p.notional_usd = rem_notional;
                    p.est_cum_funding_usd *= frac;
                }
            } else {
                st.active_positions.retain(|p| p.symbol != pos.symbol);
            }
        }
        info!(
            "[CARRY-CLOSE-OK] {} mode={} reason={} qty={:.6}/{:.6} (rem={:.6}) | rt_basis_net={:+.2}bp | est_funding=${:+.3}",
            pos.symbol,
            if leg1_was_maker { "MAKER+HEDGE" } else { "TAKER" },
            reason,
            filled1,
            total_filled2,
            rem_qty,
            net_rt_bps,
            pos.est_cum_funding_usd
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
    }

    fn refresh_kpis_and_persist(
        &self,
        quotes: &[CarryCandidateQuote],
        now: i64,
        usdt_usd_rate: f64,
    ) {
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

            let pool_snaps = self.risk.lock().pool_margin_snapshots();
            let rebalance_plan = compute_pool_rebalance_plan(&pool_snaps);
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
            st.top_candidates = quotes.iter().take(16).cloned().collect();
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
            last_trade_ts_us: 0,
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
        //    - HOLD if net exit is still a loss (< -2bp) while funding >= -5% (ICP/PONS regression!)
        //    - EXIT cleanly once accrued funding or basis brings total net >= -2bp and basis >= -6bp!
        let t_9h = opened + 9 * 3_600_000_000;
        assert_eq!(
            evaluate_carry_exit(&cfg, &pos, t_9h, 4.0, 4.5, -5.0, None, false),
            ExitDecision::Hold
        );
        let mut funded_pos = pos.clone();
        funded_pos.est_cum_funding_usd = 0.16; // +8.9bp funding => 5.5 - 5.0 - 9.0 + 8.9 = +0.4bp >= -2bp
        assert_eq!(
            evaluate_carry_exit(&cfg, &funded_pos, t_9h, 4.0, 4.5, -5.0, None, false),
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
        // Soft exits NEVER allow dual-Taker fallback; emergency exits DO!
        assert!(!allow_taker_fallback_on_close("apr_decay", true));
        assert!(!allow_taker_fallback_on_close("apr_decay_live", true));
        assert!(!allow_taker_fallback_on_close("smart_rotation", true));
        assert!(!allow_taker_fallback_on_close("basis_take_profit", true));
        assert!(allow_taker_fallback_on_close("funding_flip", true));
        assert!(allow_taker_fallback_on_close("liq_distance_guard", true));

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
            last_trade_ts_us: 0,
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
            last_trade_ts_us: 0,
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
            last_trade_ts_us: 0,
        };
        // apr_decay while non-inverted & < 72h -> net_floor = -2.0 + 7.6 - 7.0 = -1.4bp
        let min_b = soft_close_min_basis_bps(&cfg, &pos, "apr_decay", 24.0, 0.0);
        assert!((min_b - (-1.4)).abs() < 1e-6);
        let guard = MakerBasisGuard::SoftClose {
            min_close_basis_bps: min_b,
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
        // Normal 7.6bp RT pair requires >= 0.0bp; ultra-low-fee (4.5bp) + >=50% hist APR allows -1.5bp
        assert_eq!(effective_max_entry_adverse_basis_bps(&cfg, 7.6, 40.0), 0.0);
        assert_eq!(effective_max_entry_adverse_basis_bps(&cfg, 4.5, 65.0), 1.5);
        assert_eq!(effective_max_entry_adverse_basis_bps(&cfg, 4.5, 30.0), 0.0);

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

        // Negative basis (-1bp) on normal pair MUST be blocked by basis<0.0bp
        let q_neg = score_carry_pair_with_exec_and_impact(
            &cfg,
            "ONDO",
            AssetClass::Crypto,
            VenueId::PopDex,
            VenueId::HlMain,
            &VenueFundingData { live_apr_pct: 80.0, avg24_apr_pct: 60.0, avg72_apr_pct: 55.0, has_hist: true, vol_24h_usd: Some(500_000.0) },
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
}
