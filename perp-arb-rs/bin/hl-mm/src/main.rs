mod config;
mod oms;
mod quoter;
mod replay;
mod sim;
mod state;

use anyhow::{anyhow, Result};
use arb_core::{now_ms, now_us, OrderStatus, Side, VenueId};
use arb_venues::arcus::ArcusAdapter;
use arb_venues::binance::BinanceFuturesLeader;
use arb_venues::bulk::BulkAdapter;
use arb_venues::hyperliquid::signer::HlSigner;
use arb_venues::hyperliquid::HyperliquidAdapter;
use arb_venues::traits::{
    ExchangeAdapter, MakerOrderReq, MarketEvent, ModifyOrderReq, PrivateEvent, SharedBooks,
    SharedSpecs, TakerOrderReq,
};
use clap::Parser;
use config::{MmConfig, TrackConfig};
use oms::{LiveOmsGuard, LiveOrders, LiveRestingOrder, LiveSlotStatus};
use parking_lot::RwLock;
use quoter::{compute_quote, needs_requote, QuoteSideTarget, SymbolSignalState, TrackKind};
use replay::{run_ab_replay_cli, TapeRecorder};
use sim::{MarkoutTracker, ShadowOrders};
use state::{
    append_jsonl, cst_day_key, write_json_atomic, EquityLogRecord, FillLogRecord, MmStateSnapshot,
    QuotaSnapshotJson, SymbolLedger, SymbolSnapshotJson, TrackSummaryJson,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

#[derive(Parser, Debug)]
#[command(
    name = "hl-mm",
    about = "Hyperliquid Pure-Maker MM Engine v2.3 (Live-Safe OMS + Conservative Shadow + Same-Tape A/B Replay)"
)]
struct Args {
    #[arg(long, default_value = "config/mm.toml")]
    config: PathBuf,
    /// Optional dedicated env file loaded BEFORE default `.env` (for isolated --live MM wallet)
    #[arg(long)]
    env_file: Option<PathBuf>,
    /// Enable LIVE trading (requires isolated MM_HL_PRIVATE_KEY & MM_HL_ACCOUNT_ADDRESS)
    #[arg(long, default_value_t = false)]
    live: bool,
    /// Explicit Shadow Mode flag (default when --live is not passed)
    #[arg(long, default_value_t = false)]
    shadow: bool,
    /// Run offline same-tape A/B exit-parameter replay on a recorded JSONL tape and exit
    #[arg(long)]
    replay: Option<PathBuf>,
}

#[derive(Debug, Clone)]
struct SymbolMeta {
    key: String,
    symbol: String,
    track: TrackKind,
    maker_venue: VenueId,
    /// External leader `(venue, leader_symbol)`; `None` means self-anchored robust micro-EMA (`xyz-spike`).
    leader: Option<(VenueId, String)>,
}

#[derive(Default)]
struct QuotaState {
    live_polled: bool,
    hl_used: u64,
    hl_cap: u64,
    hl_cum_vlm_usd: f64,
    throttled: bool,
    paused_entries: bool,
}

fn sym_key(venue: VenueId, sym: &str) -> String {
    format!("{}:{}", venue, sym)
}

fn track_cfg(cfg: &MmConfig, tk: TrackKind) -> &TrackConfig {
    match tk {
        TrackKind::IoMaker => &cfg.track_io,
        TrackKind::IoGrid => &cfg.track_io_grid,
        TrackKind::AltSpike => &cfg.track_alt,
        TrackKind::XyzSpike => &cfg.track_xyz,
        TrackKind::ArcusSpike => &cfg.track_arcus,
        TrackKind::BulkMaker => &cfg.track_bulk,
    }
}

fn adapter_for_venue<'a>(
    venue: VenueId,
    io_adapter: &'a Option<Arc<HyperliquidAdapter>>,
    hl_main_adapter: &'a Option<Arc<HyperliquidAdapter>>,
    xyz_adapter: &'a Option<Arc<HyperliquidAdapter>>,
) -> Option<&'a Arc<HyperliquidAdapter>> {
    match venue {
        VenueId::EntropyIo => io_adapter.as_ref(),
        VenueId::HlMain => hl_main_adapter.as_ref(),
        VenueId::HlXyz => xyz_adapter.as_ref(),
        _ => None,
    }
}

/// Cancel resting live orders on a single symbol (L0 and/or outer grid rungs) with explicit
/// exchange confirmation tracking. Supports both `cloid` batch cancel AND `oid` fallback.
/// NEVER drops a local resting order unless the exchange confirms cancellation!
async fn cancel_live_items(
    adp: &HyperliquidAdapter,
    sym: &str,
    lo: &mut LiveOrders,
    items: Vec<(Side, String, String)>,
    now: i64,
) -> (bool, bool) {
    let mut cloid_items: Vec<(Side, String, String, String)> = Vec::new();
    let mut oid_only_items: Vec<(Side, String, String)> = Vec::new();
    for (side, oid, cloid) in items {
        if !cloid.is_empty() {
            cloid_items.push((side, sym.to_string(), oid, cloid));
        } else if !oid.is_empty() {
            oid_only_items.push((side, sym.to_string(), oid));
        } else {
            lo.needs_reconcile = true;
        }
    }
    if cloid_items.is_empty() && oid_only_items.is_empty() {
        return (false, false);
    }
    lo.last_action_ms = now;
    let mut all_ok = true;

    if !cloid_items.is_empty() {
        let req: Vec<(String, String)> = cloid_items
            .iter()
            .map(|(_, s, _, c)| (s.clone(), c.clone()))
            .collect();
        match adp.batch_cancel_by_cloid_detailed(req).await {
            Ok(outcomes) => {
                for ((side, _, oid, cloid), r) in cloid_items.iter().zip(outcomes.iter()) {
                    match r {
                        Ok(()) => lo.on_cancel_ack(*side, oid, cloid, Ok(())),
                        Err(e) => {
                            warn!("[hl-mm] LIVE cancel rejected {} {:?} cloid={}: {}", sym, side, cloid, e);
                            lo.on_cancel_ack(*side, oid, cloid, Err(e.as_str()));
                            all_ok = false;
                        }
                    }
                }
            }
            Err(e) => {
                warn!("[hl-mm] LIVE batch_cancel failed {}: {}", sym, e);
                for (side, _, oid, cloid) in &cloid_items {
                    lo.on_cancel_ack(*side, oid, cloid, Err(e.as_str()));
                }
                all_ok = false;
            }
        }
    }

    for (side, s, oid) in &oid_only_items {
        match adp.cancel_order(s, oid, "").await {
            Ok(()) => lo.on_cancel_ack(*side, oid, "", Ok(())),
            Err(e) => {
                warn!("[hl-mm] LIVE oid-cancel rejected {} {:?} oid={}: {}", sym, side, oid, e);
                lo.on_cancel_ack(*side, oid, "", Err(e.as_str()));
                all_ok = false;
            }
        }
    }
    (true, all_ok)
}

/// Cancel ALL resting live orders (L0 + outer grid rungs) on requested sides for a symbol.
async fn cancel_live_sides(
    adp: &HyperliquidAdapter,
    sym: &str,
    lo: &mut LiveOrders,
    cancel_bid: bool,
    cancel_ask: bool,
    now: i64,
) -> (bool, bool) {
    let mut items: Vec<(Side, String, String)> = Vec::new();
    for (side, want) in [(Side::Buy, cancel_bid), (Side::Sell, cancel_ask)] {
        if !want {
            continue;
        }
        for (oid, cloid) in lo.begin_cancel_all_side(side, true, true, now, 1200) {
            items.push((side, oid, cloid));
        }
    }
    cancel_live_items(adp, sym, lo, items, now).await
}

/// Cancel ALL resting open orders for our managed symbols on `venue` and verify 0 remain via
/// `frontendOpenOrders` (never touches unmanaged symbols belonging to other bots!).
async fn emergency_cancel_managed_on_venue(
    venue: VenueId,
    adp: &HyperliquidAdapter,
    managed_syms: &HashSet<String>,
    live_orders: &mut HashMap<String, LiveOrders>,
    now: i64,
) -> bool {
    let mut all_ok = true;
    // 1. Cancel every locally tracked resting order (including flat symbols!)
    for sym in managed_syms {
        let k = sym_key(venue, sym);
        if let Some(lo) = live_orders.get_mut(&k) {
            let has_b = lo.has_any_side(Side::Buy);
            let has_a = lo.has_any_side(Side::Sell);
            if has_b || has_a {
                let (_, ok) = cancel_live_sides(adp, sym, lo, has_b, has_a, now).await;
                if !ok {
                    all_ok = false;
                }
            }
        }
    }
    // 2. Verify against authoritative exchange openOrders and cancel any stragglers for managed syms
    match adp.fetch_open_orders().await {
        Ok(oo) => {
            let mut remaining = 0usize;
            for o in oo {
                let su = o.symbol.to_uppercase();
                if !managed_syms.contains(&su) {
                    continue;
                }
                remaining += 1;
                if let Err(e) = adp.cancel_order(&su, &o.order_id, &o.cloid).await {
                    warn!("[hl-mm] emergency cancel straggler {}:{} oid={} failed: {}", venue, su, o.order_id, e);
                    all_ok = false;
                }
            }
            if remaining > 0 {
                // Re-verify 0 remaining managed orders
                match adp.fetch_open_orders().await {
                    Ok(after) => {
                        let left = after
                            .iter()
                            .filter(|o| managed_syms.contains(&o.symbol.to_uppercase()))
                            .count();
                        if left > 0 {
                            warn!("[hl-mm] emergency cancel verify on {} still sees {} open orders", venue, left);
                            all_ok = false;
                        }
                    }
                    Err(e) => {
                        warn!("[hl-mm] emergency cancel re-verify failed on {}: {}", venue, e);
                        all_ok = false;
                    }
                }
            }
        }
        Err(e) => {
            warn!("[hl-mm] fetch_open_orders failed during emergency cancel on {}: {}", venue, e);
            all_ok = false;
        }
    }
    all_ok
}

/// Lightweight order-only reconciliation for a live venue: syncs `live_orders` against
/// `frontendOpenOrders` WITHOUT overwriting `ledger.qty` (cannot race with WS `PrivateEvent::Fill`!).
async fn reconcile_live_orders_only(
    venue: VenueId,
    adp: &HyperliquidAdapter,
    managed_syms: &HashSet<String>,
    oms_guard: &mut LiveOmsGuard,
    live_orders: &mut HashMap<String, LiveOrders>,
) -> Result<()> {
    let oo = adp.fetch_open_orders().await?;
    let rep = oms_guard.apply_open_orders_reconcile(venue, managed_syms, &oo, live_orders);
    if !rep.orphan_orders_to_cancel.is_empty() {
        for (sym, oid, cloid) in &rep.orphan_orders_to_cancel {
            if let Err(e) = adp.cancel_order(sym, oid, cloid).await {
                warn!("[hl-mm] orders-reconcile cancel duplicate {}:{} oid={} failed: {}", venue, sym, oid, e);
                let k = sym_key(venue, sym);
                if let Some(lo) = live_orders.get_mut(&k) {
                    lo.needs_reconcile = true;
                }
            }
        }
    }
    info!(
        "[hl-mm] LIVE orders-only reconciled {} | orders_restored={} | duplicates_canceled={}",
        venue,
        rep.orders_restored,
        rep.orphan_orders_to_cancel.len(),
    );
    Ok(())
}

/// Full authoritative live reconciliation for one maker venue: fetches account snapshot + open orders,
/// restores exact positions and resting orders into local ledgers/OMS, and cancels duplicate-side orphans.
async fn reconcile_live_venue(
    venue: VenueId,
    adp: &HyperliquidAdapter,
    managed_syms: &HashSet<String>,
    oms_guard: &mut LiveOmsGuard,
    ledgers: &mut HashMap<String, SymbolLedger>,
    live_orders: &mut HashMap<String, LiveOrders>,
    now: i64,
) -> Result<(f64, f64)> {
    let snap_start_us = now_us();
    let snap = adp.fetch_account_snapshot().await?;
    let oo = adp.fetch_open_orders().await?;
    oms_guard.record_pos_reconcile_start(venue, snap_start_us);
    let rep = oms_guard.apply_exchange_reconcile(
        venue,
        managed_syms,
        &snap,
        &oo,
        live_orders,
        |sym, sz, epx| {
            let k = sym_key(venue, sym);
            if let Some(l) = ledgers.get_mut(&k) {
                l.restore_exchange_position(sz, epx, now);
            }
        },
    );
    if !rep.orphan_orders_to_cancel.is_empty() {
        let mut all_canceled = true;
        for (sym, oid, cloid) in &rep.orphan_orders_to_cancel {
            if let Err(e) = adp.cancel_order(sym, oid, cloid).await {
                warn!("[hl-mm] reconcile cancel duplicate {}:{} oid={} failed: {}", venue, sym, oid, e);
                all_canceled = false;
            }
        }
        if all_canceled {
            if let Some(vh) = oms_guard.venues.get_mut(&venue) {
                if !vh.pending_cancel_all {
                    vh.reconciled = true;
                    vh.freeze_reason = None;
                }
            }
        }
    }
    let mut restored_upnl = 0.0f64;
    for p in &snap.positions {
        let su = p.symbol.to_uppercase();
        if managed_syms.contains(&su) && p.size.abs() > 1e-12 {
            restored_upnl += p.unrealized_pnl.unwrap_or(0.0);
        }
    }
    info!(
        "[hl-mm] LIVE reconciled {} | equity=${:.2} (restored_upnl=${:+.2}) | positions_restored={} | orders_restored={} | duplicates_canceled={}",
        venue,
        snap.equity_usd,
        restored_upnl,
        rep.positions_restored,
        rep.orders_restored,
        rep.orphan_orders_to_cancel.len(),
    );
    Ok((snap.equity_usd, restored_upnl))
}

/// Recover persistent live initial capital & CST day-start equity from `equity.jsonl` so restarts
/// never reset cumulative/daily PnL baselines on `/mm/`.
fn load_live_equity_baselines(equity_path: &Path, today_cst_key: &str) -> (Option<f64>, Option<f64>) {
    let Ok(text) = std::fs::read_to_string(equity_path) else {
        return (None, None);
    };
    let mut first_eq: Option<f64> = None;
    let mut prev_day_close: Option<f64> = None;
    let mut today_first: Option<f64> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("mode").and_then(|x| x.as_str()) != Some("live") {
            continue;
        }
        let eq = v.get("equity_usd").and_then(|x| x.as_f64()).unwrap_or(0.0);
        let ts = v.get("ts_ms").and_then(|x| x.as_i64()).unwrap_or(0);
        if eq <= 10.0 || ts <= 0 {
            continue;
        }
        if first_eq.is_none() {
            first_eq = Some(eq);
        }
        let d = cst_day_key(ts);
        if d.as_str() < today_cst_key {
            prev_day_close = Some(eq);
        } else if d == today_cst_key && today_first.is_none() {
            today_first = Some(eq);
        }
    }
    (first_eq, prev_day_close.or(today_first))
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    if let Some(ref ef) = args.env_file {
        let _ = dotenvy::from_path(ef);
    }
    let _ = dotenvy::from_path("/root/code/entropy/.env");
    let _ = dotenvy::dotenv();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cfg = MmConfig::load(&args.config)?;

    if let Some(tape_path) = &args.replay {
        return run_ab_replay_cli(&cfg, tape_path);
    }

    let is_live = args.live && !args.shadow;
    let cfg = if is_live { cfg } else { cfg.for_shadow()? };
    if !is_live {
        info!("[shadow] io_edge={} io_exit={}..{}s alt_clip={} alt_limit={} alt_dislocation={}",
            cfg.track_io.edge_bps, cfg.track_io.exit_tighten_start_sec, cfg.track_io.exit_tighten_full_sec,
            cfg.track_alt.clip_notional_usd, cfg.track_alt.max_sym_notional_usd, cfg.track_alt.max_dislocation_bps);
    }
    let mode_str = if is_live { "live" } else { "shadow" };

    info!(
        "=== hl-mm v2.4 starting | mode={} | io_maker={}({}) | io_grid={}({}) | alt_spike={}({}) | xyz_spike={}({}) | arcus_spike={}({}) | bulk_maker={}({}) | strict_sim(cap={:.1},cancel_ms={},alo_rej={}) ===",
        mode_str,
        cfg.track_io.enabled,
        cfg.track_io.symbols.len(),
        cfg.track_io_grid.enabled,
        cfg.track_io_grid.symbols.len(),
        cfg.track_alt.enabled,
        cfg.track_alt.symbols.len(),
        cfg.track_xyz.enabled,
        cfg.track_xyz.symbols.len(),
        cfg.track_arcus.enabled,
        cfg.track_arcus.symbols.len(),
        cfg.track_bulk.enabled,
        cfg.track_bulk.symbols.len(),
        cfg.shadow.trade_through_cap_mult,
        cfg.shadow.cancel_latency_ms,
        cfg.shadow.simulate_alo_reject,
    );

    // Strict wallet isolation: `--live` ONLY accepts dedicated MM_HL_PRIVATE_KEY + MM_HL_ACCOUNT_ADDRESS
    let signer: Option<Arc<HlSigner>> = if is_live {
        let pk = std::env::var("MM_HL_PRIVATE_KEY").map_err(|_| {
            anyhow!("Refusing --live start: MM_HL_PRIVATE_KEY not set (dedicated MM wallet required)")
        })?;
        let acct = std::env::var("MM_HL_ACCOUNT_ADDRESS").map_err(|_| {
            anyhow!("Refusing --live start: MM_HL_ACCOUNT_ADDRESS not set (dedicated MM wallet required)")
        })?;
        if pk.trim().is_empty() || acct.trim().is_empty() {
            return Err(anyhow!("MM_HL_PRIVATE_KEY or MM_HL_ACCOUNT_ADDRESS is empty"));
        }
        let s = HlSigner::from_hex(&pk, Some(acct.trim()), true)?;
        info!(
            "[hl-mm] LIVE signer loaded (isolated account: {}...{})",
            &s.query_address[..6.min(s.query_address.len())],
            &s.query_address[s.query_address.len().saturating_sub(4)..]
        );
        Some(Arc::new(s))
    } else {
        info!("[hl-mm] SHADOW v2.3 mode active — conservative volume-capped fills + cancel-race + ALO arrival reject");
        None
    };

    let books: SharedBooks = Arc::new(RwLock::new(HashMap::new()));
    let specs: SharedSpecs = Arc::new(RwLock::new(HashMap::new()));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (market_tx, mut market_rx) = mpsc::unbounded_channel::<MarketEvent>();
    let (private_tx, mut private_rx) = mpsc::unbounded_channel::<PrivateEvent>();

    // Multi-level `io_grid` is supported in BOTH Shadow AND Live (multi-order Live OMS);
    // Arcus / Bulk remain strictly Shadow-only (read-only isolation from co-located live `arb-bot`).
    let enable_io_grid = cfg.track_io_grid.enabled && !cfg.track_io_grid.symbols.is_empty();
    let enable_arcus_shadow = !is_live && cfg.track_arcus.enabled && !cfg.track_arcus.symbols.is_empty();
    let enable_bulk_shadow = !is_live && cfg.track_bulk.enabled && !cfg.track_bulk.symbols.is_empty();
    if is_live && (cfg.track_arcus.enabled || cfg.track_bulk.enabled) {
        warn!("[hl-mm] ignoring track_arcus/track_bulk in --live mode (Shadow-only tracks)");
    }

    // Instantiate adapters (ensure exactly ONE enabled HL maker adapter reports unified Spot USDC equity
    // so disabling track_io does not cause `--live` boot to see equity == 0 on a Unified Account!)
    let io_reports_spot = cfg.track_io.enabled || enable_io_grid;
    let hlm_reports_spot = !io_reports_spot && cfg.track_alt.enabled;
    let xyz_reports_spot = !io_reports_spot && !hlm_reports_spot && cfg.track_xyz.enabled;

    let io_adapter = if cfg.track_io.enabled || enable_io_grid {
        Some(Arc::new(
            HyperliquidAdapter::new(
                VenueId::EntropyIo,
                "io".to_string(),
                signer.clone(),
                Arc::clone(&books),
                Arc::clone(&specs),
            )
            .with_spot_in_equity(io_reports_spot)
            .with_public_trades(true),
        ))
    } else {
        None
    };

    let xyz_adapter = if cfg.track_io.enabled || cfg.track_xyz.enabled {
        Some(Arc::new(
            HyperliquidAdapter::new(
                VenueId::HlXyz,
                "xyz".to_string(),
                if cfg.track_xyz.enabled { signer.clone() } else { None },
                Arc::clone(&books),
                Arc::clone(&specs),
            )
            .with_spot_in_equity(xyz_reports_spot)
            .with_public_trades(cfg.track_xyz.enabled),
        ))
    } else {
        None
    };

    let hl_main_adapter = if cfg.track_alt.enabled {
        Some(Arc::new(
            HyperliquidAdapter::new(
                VenueId::HlMain,
                String::new(),
                signer.clone(),
                Arc::clone(&books),
                Arc::clone(&specs),
            )
            .with_spot_in_equity(hlm_reports_spot)
            .with_public_trades(true),
        ))
    } else {
        None
    };

    let binance_leader = if cfg.track_alt.enabled || enable_arcus_shadow || enable_bulk_shadow {
        Some(Arc::new(BinanceFuturesLeader::new(
            Arc::clone(&books),
            Arc::clone(&specs),
        )))
    } else {
        None
    };

    let arcus_adapter = if enable_arcus_shadow {
        Some(Arc::new(
            ArcusAdapter::new(None, Arc::clone(&books), Arc::clone(&specs))
                .with_public_trades(true),
        ))
    } else {
        None
    };

    let bulk_adapter = if enable_bulk_shadow {
        Some(Arc::new(
            BulkAdapter::new(
                None,
                None,
                Arc::clone(&books),
                Arc::clone(&specs),
                market_tx.clone(),
                private_tx.clone(),
            )?
            .with_public_trades(true),
        ))
    } else {
        None
    };

    // Merge all `xyz` symbols needed across Track 1 Leaders + Track 3 Makers
    let mut xyz_want: Vec<String> = Vec::new();
    let mut xyz_seen: HashSet<String> = HashSet::new();
    if cfg.track_io.enabled {
        for sym in &cfg.track_io.symbols {
            let su = sym.to_uppercase();
            let lsym = cfg
                .track_io
                .leader_overrides
                .get(&su)
                .map(|s| s.to_uppercase())
                .unwrap_or_else(|| su.clone());
            if xyz_seen.insert(lsym.clone()) {
                xyz_want.push(lsym);
            }
        }
    }
    if cfg.track_xyz.enabled {
        for sym in &cfg.track_xyz.symbols {
            let su = sym.to_uppercase();
            if xyz_seen.insert(su.clone()) {
                xyz_want.push(su);
            }
        }
    }
    let xyz_loaded: HashSet<String> = if let Some(xyz) = &xyz_adapter {
        let reqs: Vec<(String, Option<String>)> = xyz_want.iter().map(|s| (s.clone(), None)).collect();
        xyz.load_markets(&reqs).await?.into_iter().collect()
    } else {
        HashSet::new()
    };

    let mut symbol_metas: HashMap<String, SymbolMeta> = HashMap::new();
    let mut leader_to_keys: HashMap<(VenueId, String), Vec<String>> = HashMap::new();
    let mut managed_syms_by_venue: HashMap<VenueId, HashSet<String>> = HashMap::new();

    // Track 1 (`io-maker`, anchored to `hl-xyz`) & Track 1b (`io-grid`, self-anchored multi-level wide-spread pre-IPO)
    if let Some(io) = &io_adapter {
        let mut io_want: Vec<String> = Vec::new();
        let mut io_seen: HashSet<String> = HashSet::new();
        if cfg.track_io.enabled {
            for s in &cfg.track_io.symbols {
                let su = s.to_uppercase();
                if io_seen.insert(su.clone()) {
                    io_want.push(su);
                }
            }
        }
        if enable_io_grid {
            for s in &cfg.track_io_grid.symbols {
                let su = s.to_uppercase();
                if io_seen.insert(su.clone()) {
                    io_want.push(su);
                }
            }
        }
        let reqs: Vec<(String, Option<String>)> = io_want.iter().map(|s| (s.clone(), None)).collect();
        let io_loaded: HashSet<String> = io.load_markets(&reqs).await?.into_iter().collect();
        if cfg.track_io.enabled {
            for sym in &cfg.track_io.symbols {
                let su = sym.to_uppercase();
                let lsym = cfg
                    .track_io
                    .leader_overrides
                    .get(&su)
                    .map(|s| s.to_uppercase())
                    .unwrap_or_else(|| su.clone());
                if io_loaded.contains(&su) && xyz_loaded.contains(&lsym) {
                    let k = sym_key(VenueId::EntropyIo, &su);
                    managed_syms_by_venue
                        .entry(VenueId::EntropyIo)
                        .or_default()
                        .insert(su.clone());
                    symbol_metas.insert(
                        k.clone(),
                        SymbolMeta {
                            key: k.clone(),
                            symbol: su.clone(),
                            track: TrackKind::IoMaker,
                            maker_venue: VenueId::EntropyIo,
                            leader: Some((VenueId::HlXyz, lsym.clone())),
                        },
                    );
                    leader_to_keys
                        .entry((VenueId::HlXyz, lsym))
                        .or_default()
                        .push(k);
                } else {
                    warn!(
                        "[track_io] skipping {} (io_loaded={} xyz_leader={} loaded={})",
                        su,
                        io_loaded.contains(&su),
                        lsym,
                        xyz_loaded.contains(&lsym)
                    );
                }
            }
        }
        if enable_io_grid {
            for sym in &cfg.track_io_grid.symbols {
                let su = sym.to_uppercase();
                let k = sym_key(VenueId::EntropyIo, &su);
                if symbol_metas.contains_key(&k) {
                    warn!("[track_io_grid] skipping {} (already registered on track_io)", su);
                    continue;
                }
                if io_loaded.contains(&su) {
                    managed_syms_by_venue
                        .entry(VenueId::EntropyIo)
                        .or_default()
                        .insert(su.clone());
                    symbol_metas.insert(
                        k.clone(),
                        SymbolMeta {
                            key: k,
                            symbol: su,
                            track: TrackKind::IoGrid,
                            maker_venue: VenueId::EntropyIo,
                            leader: None,
                        },
                    );
                } else {
                    warn!("[track_io_grid] skipping {} (not found on entropy-io)", su);
                }
            }
        }
    }

    // Load ALL Binance Futures leader symbols needed across alt-spike + arcus-spike + bulk-maker in ONE call
    let bn_loaded: HashSet<String> = if let Some(bn) = &binance_leader {
        let mut bn_want: Vec<String> = Vec::new();
        let mut bn_seen: HashSet<String> = HashSet::new();
        for (en, tcfg) in [
            (cfg.track_alt.enabled, &cfg.track_alt),
            (enable_arcus_shadow, &cfg.track_arcus),
            (enable_bulk_shadow, &cfg.track_bulk),
        ] {
            if !en {
                continue;
            }
            for sym in &tcfg.symbols {
                let su = sym.to_uppercase();
                let lsym = tcfg
                    .leader_overrides
                    .get(&su)
                    .map(|s| s.to_uppercase())
                    .unwrap_or_else(|| su.clone());
                if bn_seen.insert(lsym.clone()) {
                    bn_want.push(lsym);
                }
            }
        }
        let reqs: Vec<(String, Option<String>)> = bn_want.iter().map(|s| (s.clone(), None)).collect();
        bn.load_markets(&reqs).await?.into_iter().collect()
    } else {
        HashSet::new()
    };

    // Track 2: alt-spike anchored to Binance Futures
    if let Some(hlm) = &hl_main_adapter {
        let reqs: Vec<(String, Option<String>)> = cfg
            .track_alt
            .symbols
            .iter()
            .map(|s| (s.to_uppercase(), None))
            .collect();
        let hlm_loaded: HashSet<String> = hlm.load_markets(&reqs).await?.into_iter().collect();
        for sym in &cfg.track_alt.symbols {
            let su = sym.to_uppercase();
            let lsym = cfg
                .track_alt
                .leader_overrides
                .get(&su)
                .map(|s| s.to_uppercase())
                .unwrap_or_else(|| su.clone());
            if hlm_loaded.contains(&su) && bn_loaded.contains(&lsym) {
                let k = sym_key(VenueId::HlMain, &su);
                managed_syms_by_venue
                    .entry(VenueId::HlMain)
                    .or_default()
                    .insert(su.clone());
                symbol_metas.insert(
                    k.clone(),
                    SymbolMeta {
                        key: k.clone(),
                        symbol: su.clone(),
                        track: TrackKind::AltSpike,
                        maker_venue: VenueId::HlMain,
                        leader: Some((VenueId::BinanceF, lsym.clone())),
                    },
                );
                leader_to_keys
                    .entry((VenueId::BinanceF, lsym))
                    .or_default()
                    .push(k);
            } else {
                warn!(
                    "[track_alt] skipping {} (hl_main={} binance_f={})",
                    su,
                    hlm_loaded.contains(&su),
                    bn_loaded.contains(&lsym)
                );
            }
        }
    }

    // Track 3: xyz-spike (0.30bp Growth Mode self-anchored event-driven burst fade)
    if cfg.track_xyz.enabled {
        for sym in &cfg.track_xyz.symbols {
            let su = sym.to_uppercase();
            if xyz_loaded.contains(&su) {
                let k = sym_key(VenueId::HlXyz, &su);
                managed_syms_by_venue
                    .entry(VenueId::HlXyz)
                    .or_default()
                    .insert(su.clone());
                symbol_metas.insert(
                    k.clone(),
                    SymbolMeta {
                        key: k,
                        symbol: su,
                        track: TrackKind::XyzSpike,
                        maker_venue: VenueId::HlXyz,
                        leader: None,
                    },
                );
            } else {
                warn!("[track_xyz] skipping {} (not found on xyz)", su);
            }
        }
    }

    // Track 4: arcus-spike (Shadow-only read-only event-driven burst fade anchored to Binance Futures)
    if let Some(arcus) = &arcus_adapter {
        let reqs: Vec<(String, Option<String>)> = cfg
            .track_arcus
            .symbols
            .iter()
            .map(|s| (s.to_uppercase(), None))
            .collect();
        match arcus.load_markets(&reqs).await {
            Ok(loaded_vec) => {
                let arcus_loaded: HashSet<String> = loaded_vec.into_iter().collect();
                for sym in &cfg.track_arcus.symbols {
                    let su = sym.to_uppercase();
                    let lsym = cfg
                        .track_arcus
                        .leader_overrides
                        .get(&su)
                        .map(|s| s.to_uppercase())
                        .unwrap_or_else(|| su.clone());
                    if arcus_loaded.contains(&su) && bn_loaded.contains(&lsym) {
                        let k = sym_key(VenueId::Arcus, &su);
                        managed_syms_by_venue
                            .entry(VenueId::Arcus)
                            .or_default()
                            .insert(su.clone());
                        symbol_metas.insert(
                            k.clone(),
                            SymbolMeta {
                                key: k.clone(),
                                symbol: su.clone(),
                                track: TrackKind::ArcusSpike,
                                maker_venue: VenueId::Arcus,
                                leader: Some((VenueId::BinanceF, lsym.clone())),
                            },
                        );
                        leader_to_keys
                            .entry((VenueId::BinanceF, lsym))
                            .or_default()
                            .push(k);
                    } else {
                        warn!(
                            "[track_arcus] skipping {} (arcus={} binance_f={})",
                            su,
                            arcus_loaded.contains(&su),
                            bn_loaded.contains(&lsym)
                        );
                    }
                }
            }
            Err(e) => warn!("[track_arcus] load_markets failed (skipping Arcus shadow): {:#}", e),
        }
    }

    // Track 5: bulk-maker (Shadow-only read-only 0.00bp Maker anchored to Binance Futures)
    let mut bulk_stream_syms: Vec<String> = Vec::new();
    if let Some(bulk) = &bulk_adapter {
        let reqs: Vec<(String, Option<String>)> = cfg
            .track_bulk
            .symbols
            .iter()
            .map(|s| (s.to_uppercase(), None))
            .collect();
        match bulk.load_markets(&reqs).await {
            Ok(()) => {
                for sym in &cfg.track_bulk.symbols {
                    let su = sym.to_uppercase();
                    let lsym = cfg
                        .track_bulk
                        .leader_overrides
                        .get(&su)
                        .map(|s| s.to_uppercase())
                        .unwrap_or_else(|| su.clone());
                    let has_bulk = specs.read().contains_key(&(VenueId::Bulk, su.clone()));
                    if has_bulk && bn_loaded.contains(&lsym) {
                        let k = sym_key(VenueId::Bulk, &su);
                        managed_syms_by_venue
                            .entry(VenueId::Bulk)
                            .or_default()
                            .insert(su.clone());
                        bulk_stream_syms.push(su.clone());
                        symbol_metas.insert(
                            k.clone(),
                            SymbolMeta {
                                key: k.clone(),
                                symbol: su.clone(),
                                track: TrackKind::BulkMaker,
                                maker_venue: VenueId::Bulk,
                                leader: Some((VenueId::BinanceF, lsym.clone())),
                            },
                        );
                        leader_to_keys
                            .entry((VenueId::BinanceF, lsym))
                            .or_default()
                            .push(k);
                    } else {
                        warn!(
                            "[track_bulk] skipping {} (bulk={} binance_f={})",
                            su,
                            has_bulk,
                            bn_loaded.contains(&lsym)
                        );
                    }
                }
            }
            Err(e) => warn!("[track_bulk] load_markets failed (skipping Bulk shadow): {:#}", e),
        }
    }

    if symbol_metas.is_empty() {
        return Err(anyhow!("No active symbols loaded across any track!"));
    }

    // Calibrate account fee tier from live HL `userFees` (read-only; works in BOTH Live and Shadow!)
    let fee_probe_addr = std::env::var("MM_HL_ACCOUNT_ADDRESS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("HL_ACCOUNT_ADDRESS").ok().filter(|s| !s.trim().is_empty()))
        .or_else(|| std::env::var("HYPERLIQUID_ACCOUNT_ADDRESS").ok().filter(|s| !s.trim().is_empty()));
    if let Some(adp) = io_adapter.as_ref().or(hl_main_adapter.as_ref()).or(xyz_adapter.as_ref()) {
        match adp.fetch_user_fees(fee_probe_addr.as_deref()).await {
            Ok((base_maker_bps, base_taker_bps)) => {
                info!(
                    "[hl-mm] calibrated HL account userFees: base perp maker={:.2}bp taker={:.2}bp (HIP-3 Growth 0.2x => {:.2}bp/{:.2}bp)",
                    base_maker_bps,
                    base_taker_bps,
                    base_maker_bps * 0.2,
                    base_taker_bps * 0.2
                );
                let mut sp = specs.write();
                for ((v, _), spec) in sp.iter_mut() {
                    if *v == VenueId::HlMain {
                        spec.maker_fee_bps = base_maker_bps;
                        spec.taker_fee_bps = base_taker_bps;
                    } else if matches!(*v, VenueId::EntropyIo | VenueId::HlXyz) {
                        // Scale HIP-3 Growth Mode fee proportionally if base tier differs from 1.50bp
                        let scale = if base_maker_bps > 0.0 { base_maker_bps / 1.50 } else { 1.0 };
                        spec.maker_fee_bps = (spec.maker_fee_bps * scale * 1000.0).round() / 1000.0;
                        spec.taker_fee_bps = (spec.taker_fee_bps * scale * 1000.0).round() / 1000.0;
                    }
                }
            }
            Err(e) => {
                warn!("[hl-mm] userFees check skipped (using default tier): {:#}", e);
            }
        }
    }

    info!("[hl-mm] v2.3 loaded {} active Maker pairs", symbol_metas.len());

    let started_ts_ms = now_ms();
    let mut ledgers: HashMap<String, SymbolLedger> = HashMap::new();
    let mut signals: HashMap<String, SymbolSignalState> = HashMap::new();
    let mut shadow_orders: HashMap<String, ShadowOrders> = HashMap::new();
    let mut live_orders: HashMap<String, LiveOrders> = HashMap::new();
    let mut oms_guard = LiveOmsGuard::default();

    for v in [
        VenueId::EntropyIo,
        VenueId::HlMain,
        VenueId::HlXyz,
        VenueId::BinanceF,
        VenueId::Arcus,
        VenueId::Bulk,
    ] {
        oms_guard.register_venue(v, !is_live);
    }

    for meta in symbol_metas.values() {
        let leader_lbl = match &meta.leader {
            Some((v, lsym)) if lsym != &meta.symbol => format!("{}:{}", v.as_str(), lsym),
            Some((v, _)) => v.as_str().to_string(),
            None => "self-ema".to_string(),
        };
        let m_fee = specs
            .read()
            .get(&(meta.maker_venue, meta.symbol.clone()))
            .map(|s| s.maker_fee_bps)
            .unwrap_or(1.50);
        ledgers.insert(
            meta.key.clone(),
            SymbolLedger::new(
                meta.symbol.clone(),
                meta.track,
                meta.maker_venue.as_str(),
                &leader_lbl,
                m_fee,
            ),
        );
        signals.insert(meta.key.clone(), SymbolSignalState::default());
        shadow_orders.insert(meta.key.clone(), ShadowOrders::default());
        live_orders.insert(meta.key.clone(), LiveOrders::default());
        if meta.track == TrackKind::IoGrid {
            oms_guard.set_symbol_max_levels(
                meta.maker_venue,
                &meta.symbol,
                cfg.track_io_grid.grid_levels.max(1),
            );
        }
    }

    // Strict LIVE boot reconciliation: MUST succeed fetching equity + positions + openOrders
    // across every enabled maker venue (NEVER fall back to shadow_capital_usd on error!).
    let state_path = PathBuf::from(&cfg.general.state_path);
    let fills_path = PathBuf::from(&cfg.general.fills_path);
    let equity_path = PathBuf::from(&cfg.general.equity_path);
    let mut cur_day = cst_day_key(started_ts_ms);

    let mut initial_capital = cfg.general.shadow_capital_usd;
    let mut equity_cash_base = cfg.general.shadow_capital_usd;
    let mut day_start_equity = cfg.general.shadow_capital_usd;
    if is_live {
        let mut live_eq = 0.0f64;
        let mut live_restored_upnl = 0.0f64;
        for (&venue, syms) in &managed_syms_by_venue {
            let adp = adapter_for_venue(venue, &io_adapter, &hl_main_adapter, &xyz_adapter)
                .ok_or_else(|| anyhow!("Missing adapter for live maker venue {}", venue))?;
            let (eq, upnl) = reconcile_live_venue(
                venue,
                adp,
                syms,
                &mut oms_guard,
                &mut ledgers,
                &mut live_orders,
                started_ts_ms,
            )
            .await
            .map_err(|e| anyhow!("Refusing --live boot: reconcile failed on {}: {:#}", venue, e))?;
            live_eq += eq;
            live_restored_upnl += upnl;
        }
        if live_eq <= 0.0 {
            return Err(anyhow!(
                "Refusing --live boot: reconciled live HL equity=${:.2} <= 0 (will NOT fall back to shadow capital)",
                live_eq
            ));
        }
        // Subtract restored open positions' unrealized PnL from cash basis so `equity_cash_base + tot_upnl`
        // equals true exchange equity without double-counting pre-restart unrealized PnL!
        equity_cash_base = live_eq - live_restored_upnl;
        let (hist_init_cap, hist_day_open) = load_live_equity_baselines(&equity_path, &cur_day);
        initial_capital = hist_init_cap.unwrap_or(live_eq);
        day_start_equity = hist_day_open.unwrap_or(live_eq);
        info!(
            "[hl-mm] LIVE boot reconciliation PASSED | live_eq=${:.2} cash_base=${:.2} init_cap=${:.2} day_open=${:.2}",
            live_eq, equity_cash_base, initial_capital, day_start_equity
        );
    }

    // Spawn WS streams
    if let Some(io) = &io_adapter {
        io.spawn_ws(
            market_tx.clone(),
            if is_live { Some(private_tx.clone()) } else { None },
            shutdown_rx.clone(),
        );
    }
    if let Some(xyz) = &xyz_adapter {
        xyz.spawn_ws(
            market_tx.clone(),
            if is_live && cfg.track_xyz.enabled { Some(private_tx.clone()) } else { None },
            shutdown_rx.clone(),
        );
    }
    if let Some(hlm) = &hl_main_adapter {
        hlm.spawn_ws(
            market_tx.clone(),
            if is_live { Some(private_tx.clone()) } else { None },
            shutdown_rx.clone(),
        );
    }
    if let Some(bn) = &binance_leader {
        bn.spawn_ws(market_tx.clone(), shutdown_rx.clone());
    }
    if let Some(arcus) = &arcus_adapter {
        if managed_syms_by_venue.contains_key(&VenueId::Arcus) {
            arcus.spawn_tasks(market_tx.clone(), None, 0, shutdown_rx.clone());
        }
    }
    if let Some(bulk) = &bulk_adapter {
        if !bulk_stream_syms.is_empty() {
            bulk.spawn_streams(bulk_stream_syms, shutdown_rx.clone());
        }
    }

    let mut tape_recorder = if !is_live && !cfg.shadow.record_tape_path.trim().is_empty() {
        info!("[hl-mm] recording live tick+trade tape to {} (max {}MB)", cfg.shadow.record_tape_path, cfg.shadow.record_tape_max_mb);
        Some(TapeRecorder::new(
            &cfg.shadow.record_tape_path,
            cfg.shadow.record_tape_max_mb,
        ))
    } else {
        None
    };

    let mut markouts = MarkoutTracker::default();
    let mut quota = QuotaState::default();
    let mut peak_equity_usd = equity_cash_base.max(initial_capital);
    let mut max_drawdown_usd = 0.0f64;
    let mut daily_halted = false;
    let mut halt_reason: Option<String> = None;

    let mut watchdog_iv = tokio::time::interval(Duration::from_millis(250));
    let mut flush_iv = tokio::time::interval(Duration::from_millis(cfg.general.state_flush_interval_ms.max(500)));
    let mut status_iv = tokio::time::interval(Duration::from_secs(cfg.general.status_log_interval_sec.max(10)));
    let mut equity_iv = tokio::time::interval(Duration::from_secs(cfg.general.equity_flush_interval_sec.max(15)));
    let mut quota_iv = tokio::time::interval(Duration::from_secs(cfg.quota.poll_interval_sec.max(5)));

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    #[allow(clippy::too_many_arguments)]
    async fn evaluate_symbol(
        key: &str,
        now: i64,
        is_live: bool,
        mode_str: &str,
        cfg: &MmConfig,
        meta: &SymbolMeta,
        books: &SharedBooks,
        specs: &SharedSpecs,
        io_adapter: &Option<Arc<HyperliquidAdapter>>,
        hl_main_adapter: &Option<Arc<HyperliquidAdapter>>,
        xyz_adapter: &Option<Arc<HyperliquidAdapter>>,
        oms_guard: &LiveOmsGuard,
        ledgers: &mut HashMap<String, SymbolLedger>,
        signals: &mut HashMap<String, SymbolSignalState>,
        shadow_orders: &mut HashMap<String, ShadowOrders>,
        live_orders: &mut HashMap<String, LiveOrders>,
        markouts: &mut MarkoutTracker,
        quota: &QuotaState,
        daily_halted: bool,
        fills_path: &Path,
    ) {
        let adapter_opt = adapter_for_venue(meta.maker_venue, io_adapter, hl_main_adapter, xyz_adapter);

        // 0. In LIVE mode, enforce venue stream health & reconciliation gate BEFORE reading book
        if is_live {
            let leader_v = meta.leader.as_ref().map(|(v, _)| *v);
            if let Err(reason) = oms_guard.is_pair_allowed(meta.maker_venue, leader_v) {
                if let Some(l) = ledgers.get_mut(key) {
                    l.status_note = reason.to_string();
                }
                if let Some(adp) = adapter_opt {
                    if let Some(lo) = live_orders.get_mut(key) {
                        let has_b = lo.has_any_side(Side::Buy);
                        let has_a = lo.has_any_side(Side::Sell);
                        if has_b || has_a {
                            let (sent, _) = cancel_live_sides(adp, &meta.symbol, lo, has_b, has_a, now).await;
                            if sent {
                                if let Some(l) = ledgers.get_mut(key) {
                                    l.sim_requests += 1;
                                }
                            }
                        }
                        if let Some(l) = ledgers.get_mut(key) {
                            l.quote_bid = lo.bid.as_ref().map(|o| o.price);
                            l.quote_ask = lo.ask.as_ref().map(|o| o.price);
                        }
                    }
                }
                return;
            }
        }

        let (maker_bbo, leader_bbo_opt) = {
            let b = books.read();
            let mb = b
                .get(&(meta.maker_venue, meta.symbol.clone()))
                .and_then(|bk| bk.bbo());
            let lb = match &meta.leader {
                Some((lv, lsym)) => b.get(&(*lv, lsym.clone())).and_then(|bk| bk.bbo()),
                None => None,
            };
            (mb, lb)
        };
        let Some(maker_bbo) = maker_bbo else {
            return;
        };
        if meta.leader.is_some() && leader_bbo_opt.is_none() {
            return;
        }

        // Advance Shadow cancel-latency & ALO arrival validation on EVERY BBO update
        if !is_live {
            if let Some(so) = shadow_orders.get_mut(key) {
                let rejs = so.poll_lifecycle(
                    &maker_bbo,
                    now,
                    cfg.shadow.order_latency_ms,
                    cfg.shadow.simulate_alo_reject,
                );
                if rejs > 0 {
                    if let Some(l) = ledgers.get_mut(key) {
                        l.alo_rejections += rejs;
                    }
                }
            }
        }

        // 1. Stale-book protection: cancels resting orders in BOTH Shadow AND Live!
        let now_u = now_us();
        let stale_us = cfg.risk.max_book_stale_ms * 1000;
        let leader_stale = leader_bbo_opt
            .map(|lb| now_u - lb.last_update_us > stale_us)
            .unwrap_or(false);
        if now_u - maker_bbo.last_update_us > stale_us || leader_stale {
            if let Some(l) = ledgers.get_mut(key) {
                l.status_note = "stale_book".into();
            }
            if !is_live {
                if let Some(so) = shadow_orders.get_mut(key) {
                    let cb = so.request_cancel(Side::Buy, now, cfg.shadow.cancel_latency_ms);
                    let ca = so.request_cancel(Side::Sell, now, cfg.shadow.cancel_latency_ms);
                    if cb || ca {
                        so.last_action_ms = now;
                        if let Some(l) = ledgers.get_mut(key) {
                            l.sim_requests += 1;
                        }
                    }
                    if let Some(l) = ledgers.get_mut(key) {
                        l.quote_bid = so.bid.as_ref().map(|o| o.price);
                        l.quote_ask = so.ask.as_ref().map(|o| o.price);
                    }
                }
            } else if let Some(adp) = adapter_opt {
                if let Some(lo) = live_orders.get_mut(key) {
                    let has_b = lo.has_any_side(Side::Buy);
                    let has_a = lo.has_any_side(Side::Sell);
                    if has_b || has_a {
                        let (sent, _) = cancel_live_sides(adp, &meta.symbol, lo, has_b, has_a, now).await;
                        if sent {
                            if let Some(l) = ledgers.get_mut(key) {
                                l.sim_requests += 1;
                            }
                        }
                    }
                    if let Some(l) = ledgers.get_mut(key) {
                        l.quote_bid = lo.bid.as_ref().map(|o| o.price);
                        l.quote_ask = lo.ask.as_ref().map(|o| o.price);
                    }
                }
            }
            return;
        }

        let Some(spec) = specs.read().get(&(meta.maker_venue, meta.symbol.clone())).cloned() else {
            return;
        };
        let tcfg = track_cfg(cfg, meta.track);

        // Optional strict book cross (default FALSE in v2.3)
        if !is_live && cfg.shadow.allow_strict_book_cross {
            let fill_opt = shadow_orders
                .get_mut(key)
                .and_then(|so| {
                    so.cap_reductions(ledgers.get(key).map_or(0.0, |l| l.qty), &spec);
                    so.on_book_cross(&maker_bbo, now, cfg.shadow.order_latency_ms, spec.maker_fee_bps)
                });
            if let Some(sf) = fill_opt {
                if let Some(sig) = signals.get_mut(key) {
                    sig.record_fill_cooldown(sf.side, now, tcfg.post_fill_cooldown_ms);
                }
                if let Some(l) = ledgers.get_mut(key) {
                    l.last_maker_mid = maker_bbo.mid;
                    let is_open = l.is_opening_fill(sf.side);
                    let (rpnl, fee_usd, hold_s) =
                        l.apply_fill(sf.side, sf.price, sf.qty, sf.fee_bps, sf.is_taker, now);
                    markouts.push(key.to_string(), sf.side, sf.price, now, is_open);
                    let _ = append_jsonl(
                        fills_path,
                        &FillLogRecord {
                            ts_ms: now,
                            mode: mode_str,
                            track: meta.track.as_str(),
                            symbol: &meta.symbol,
                            venue: meta.maker_venue.as_str(),
                            side: if sf.side == Side::Buy { "BUY" } else { "SELL" },
                            price: sf.price,
                            qty: sf.qty,
                            notional_usd: sf.price * sf.qty,
                            fee_bps: sf.fee_bps,
                            fee_usd,
                            is_taker: sf.is_taker,
                            trigger: sf.trigger,
                            rpnl_usd: rpnl,
                            hold_sec: hold_s,
                            pos_after: l.qty,
                        },
                    );
                }
            }
        }

        let total_gross: f64 = ledgers
            .values()
            .map(|l| (l.qty * l.last_maker_mid).abs())
            .sum();

        let pos = ledgers.get(key).map(|l| l.pos_view()).unwrap_or_default();
        let sig = signals.get(key).cloned().unwrap_or_default();

        let dec = compute_quote(
            now,
            &maker_bbo,
            leader_bbo_opt.as_ref(),
            &spec,
            &sig,
            pos,
            total_gross,
            quota.paused_entries,
            daily_halted,
            tcfg,
            &cfg.risk,
        );

        if let Some(l) = ledgers.get_mut(key) {
            l.last_maker_bid = maker_bbo.bid_px;
            l.last_maker_ask = maker_bbo.ask_px;
            l.last_maker_mid = maker_bbo.mid;
            l.last_spread_bps = maker_bbo.spread_bps;
            l.last_leader_mid = leader_bbo_opt
                .map(|lb| lb.microprice)
                .unwrap_or(dec.fair_px);
            l.last_fair_px = dec.fair_px;
            l.last_basis_bps = dec.basis_bps;
            l.last_vol_bps = dec.vol_bps;
            l.status_note = dec.status_note.to_string();
        }

        // Dedicated faster requote cadence & tighter deadband ONLY when actively quoting a reducing exit!
        // Sub-min_notional dust (< $5) is treated as flat by quoter and emits opening quotes;
        // triggering 350ms/0.6bp on dust caused severe quota burn (e.g. MON dust_wait > 5 req/$v).
        let is_active_exit = dec.bid.is_some_and(|b| b.reduce_only)
            || dec.ask.is_some_and(|a| a.reduce_only);
        let base_requote_ms = if is_active_exit {
            tcfg.exit_min_requote_ms.max(100)
        } else {
            tcfg.min_requote_ms
        };
        let eff_min_requote_ms = if quota.throttled {
            ((base_requote_ms as f64) * cfg.quota.throttle_multiplier) as i64
        } else {
            base_requote_ms
        };
        let eff_deadband_bps = if is_active_exit {
            tcfg.exit_deadband_bps.max(0.1)
        } else {
            tcfg.requote_deadband_bps
        };

        // Extreme hard-stop flatten
        if let Some((close_side, close_qty, slip_px)) = dec.emergency_flatten {
            if !is_live {
                if let Some(so) = shadow_orders.get_mut(key) {
                    so.bid = None;
                    so.ask = None;
                    so.extra_bids.clear();
                    so.extra_asks.clear();
                }
                let exec_px = match close_side {
                    Side::Sell => maker_bbo.bid_px,
                    Side::Buy => maker_bbo.ask_px,
                };
                if let Some(sig) = signals.get_mut(key) {
                    sig.record_fill_cooldown(close_side, now, tcfg.post_fill_cooldown_ms);
                    sig.disarm();
                    if dec.status_note == "hard_stop_flatten" {
                        sig.record_hard_stop(now, cfg.risk.hard_stop_cooldown_sec);
                        sig.reset_self_ema(maker_bbo.mid, now);
                    } else if dec.status_note == "max_hold_flatten" {
                        sig.record_fill_cooldown(Side::Buy, now, 5_000);
                        sig.record_fill_cooldown(Side::Sell, now, 5_000);
                    }
                }
                if let Some(l) = ledgers.get_mut(key) {
                    l.sim_requests += 1;
                    l.quote_bid = None;
                    l.quote_ask = None;
                    let is_open = l.is_opening_fill(close_side);
                    let (rpnl, fee_usd, hold_s) = l.apply_fill(
                        close_side,
                        exec_px,
                        close_qty,
                        spec.taker_fee_bps,
                        true,
                        now,
                    );
                    markouts.push(key.to_string(), close_side, exec_px, now, is_open);
                    let _ = append_jsonl(
                        fills_path,
                        &FillLogRecord {
                            ts_ms: now,
                            mode: mode_str,
                            track: meta.track.as_str(),
                            symbol: &meta.symbol,
                            venue: meta.maker_venue.as_str(),
                            side: if close_side == Side::Buy { "BUY" } else { "SELL" },
                            price: exec_px,
                            qty: close_qty,
                            notional_usd: exec_px * close_qty,
                            fee_bps: spec.taker_fee_bps,
                            fee_usd,
                            is_taker: true,
                            trigger: dec.status_note,
                            rpnl_usd: rpnl,
                            hold_sec: hold_s,
                            pos_after: l.qty,
                        },
                    );
                }
            } else if cfg.risk.allow_emergency_ioc {
                if let Some(sig) = signals.get_mut(key) {
                    sig.record_fill_cooldown(close_side, now, tcfg.post_fill_cooldown_ms);
                    sig.disarm();
                    if dec.status_note == "hard_stop_flatten" {
                        sig.record_hard_stop(now, cfg.risk.hard_stop_cooldown_sec);
                        sig.reset_self_ema(maker_bbo.mid, now);
                    } else if dec.status_note == "max_hold_flatten" {
                        sig.record_fill_cooldown(Side::Buy, now, 5_000);
                        sig.record_fill_cooldown(Side::Sell, now, 5_000);
                    }
                }
                if let Some(adp) = adapter_opt {
                    let lo = live_orders.entry(key.to_string()).or_default();
                    let has_b = lo.has_any_side(Side::Buy);
                    let has_a = lo.has_any_side(Side::Sell);
                    if has_b || has_a {
                        let _ = cancel_live_sides(adp, &meta.symbol, lo, has_b, has_a, now).await;
                    }
                    let req = TakerOrderReq {
                        symbol: meta.symbol.clone(),
                        side: close_side,
                        qty: close_qty,
                        limit_px: slip_px,
                        reduce_only: true,
                        client_order_id: adp.next_cloid(),
                        is_hedge_priority: true,
                    };
                    let out = adp.send_taker_ioc(req).await;
                    warn!(
                        "[hl-mm] LIVE emergency flatten {} {:?} qty={} status={:?}",
                        key, close_side, close_qty, out.status
                    );
                }
            }
            return;
        }

        // SHADOW execution path (with realistic cancel latency + ALO arrival re-validation)
        if !is_live {
            let so = shadow_orders.entry(key.to_string()).or_default();
            let (action_sent, pulled_toxic) = so.sync_quotes(
                &dec, &maker_bbo, &spec, pos.qty, now, eff_min_requote_ms, eff_deadband_bps, &cfg.shadow,
            );
            if let Some(l) = ledgers.get_mut(key) {
                if so.thin_market && pos.qty.abs() <= 1e-12 {
                    l.status_note = "thin_market".into();
                }
                if pos.qty.abs() > 1e-12 && pos.qty.abs() * maker_bbo.mid < spec.min_notional {
                    let exit = if pos.qty > 0.0 { &so.ask } else { &so.bid };
                    l.status_note = if exit.as_ref().is_some_and(|o| o.reduce_only && o.cancel_effective_at_ms.is_none()) {
                        "dust_resting"
                    } else {
                        "dust_wait"
                    }.into();
                }
            }
            if action_sent {
                so.last_action_ms = now;
                if let Some(l) = ledgers.get_mut(key) {
                    l.sim_requests += 1;
                    if pulled_toxic {
                        l.toxic_pulls += 1;
                    }
                }
            }
            if let Some(l) = ledgers.get_mut(key) {
                l.quote_bid = so.bid.as_ref().map(|o| o.price);
                l.quote_ask = so.ask.as_ref().map(|o| o.price);
            }
            return;
        }

        // LIVE execution path (strict confirmation-gated cancel/modify/place with rem_qty tracking)
        let Some(adp) = adapter_opt else {
            return;
        };
        if !adp.is_ready_to_trade() {
            return;
        }
        let lo = live_orders.entry(key.to_string()).or_default();

        // Never place/modify new orders on a symbol awaiting exchange reconciliation!
        let want_cancel_b = dec.bid.is_none()
            && lo.has_any_side(Side::Buy)
            && (dec.urgent_cancel_bid || now - lo.last_action_ms >= eff_min_requote_ms);
        let want_cancel_a = dec.ask.is_none()
            && lo.has_any_side(Side::Sell)
            && (dec.urgent_cancel_ask || now - lo.last_action_ms >= eff_min_requote_ms);
        if want_cancel_b || want_cancel_a {
            let (sent, _) = cancel_live_sides(adp, &meta.symbol, lo, want_cancel_b, want_cancel_a, now).await;
            if sent {
                if let Some(l) = ledgers.get_mut(key) {
                    l.sim_requests += 1;
                    if (want_cancel_b && dec.urgent_cancel_bid) || (want_cancel_a && dec.urgent_cancel_ask) {
                        l.toxic_pulls += 1;
                    }
                }
            }
        }

        if lo.needs_reconcile {
            if let Some(l) = ledgers.get_mut(key) {
                l.status_note = "oms_reconciling".into();
                l.quote_bid = lo.bid.as_ref().map(|o| o.price);
                l.quote_ask = lo.ask.as_ref().map(|o| o.price);
            }
            return;
        }

        let mut to_place: Vec<(Side, bool, QuoteSideTarget, String)> = Vec::new();
        let mut to_modify: Vec<(Side, Option<usize>, QuoteSideTarget, LiveRestingOrder, String)> = Vec::new();
        let mut extra_cancel_items: Vec<(Side, String, String)> = Vec::new();

        if let Some(t) = dec.bid {
            match &lo.bid {
                None => {
                    if now - lo.last_action_ms >= eff_min_requote_ms || lo.last_action_ms == 0 || t.reduce_only {
                        to_place.push((Side::Buy, false, t, adp.next_cloid()));
                    }
                }
                Some(r) if r.status == LiveSlotStatus::Open => {
                    if r.reduce_only != t.reduce_only {
                        // Hyperliquid `batchModify` rejects flipping `reduceOnly` (false <-> true);
                        // cancel first and let the next tick place a clean order with the new flag!
                        if let Some((oid, cloid)) = lo.begin_cancel(Side::Buy, now, 1200) {
                            extra_cancel_items.push((Side::Buy, oid, cloid));
                        }
                    } else if needs_requote(
                        r.price,
                        r.rem_qty,
                        &t,
                        lo.last_action_ms,
                        now,
                        eff_min_requote_ms,
                        eff_deadband_bps,
                    ) {
                        to_modify.push((Side::Buy, None, t, r.clone(), adp.next_cloid()));
                    }
                }
                Some(_) => {} // Canceling in-flight -> wait for confirmation!
            }
        }
        if let Some(t) = dec.ask {
            match &lo.ask {
                None => {
                    if now - lo.last_action_ms >= eff_min_requote_ms || lo.last_action_ms == 0 || t.reduce_only {
                        to_place.push((Side::Sell, false, t, adp.next_cloid()));
                    }
                }
                Some(r) if r.status == LiveSlotStatus::Open => {
                    if r.reduce_only != t.reduce_only {
                        // Hyperliquid `batchModify` rejects flipping `reduceOnly` (false <-> true);
                        // cancel first and let the next tick place a clean order with the new flag!
                        if let Some((oid, cloid)) = lo.begin_cancel(Side::Sell, now, 1200) {
                            extra_cancel_items.push((Side::Sell, oid, cloid));
                        }
                    } else if needs_requote(
                        r.price,
                        r.rem_qty,
                        &t,
                        lo.last_action_ms,
                        now,
                        eff_min_requote_ms,
                        eff_deadband_bps,
                    ) {
                        to_modify.push((Side::Sell, None, t, r.clone(), adp.next_cloid()));
                    }
                }
                Some(_) => {}
            }
        }

        // Multi-level outer grid diff sync (`extra_bids` / `extra_asks`) for `io-grid` Live OMS.
        // Uses calm outer deadband (>=6bp) and pairs drifted rungs into `batch_modify_maker` so queue
        // priority is preserved and API request count stays minimal (<0.4 req/$).
        let outer_deadband = eff_deadband_bps.max(6.0);
        for (side, targets, urgent) in [
            (Side::Buy, &dec.extra_bids, dec.urgent_cancel_bid),
            (Side::Sell, &dec.extra_asks, dec.urgent_cancel_ask),
        ] {
            if targets.is_empty() && lo.extras(side).is_empty() {
                continue;
            }
            if targets.is_empty() {
                if urgent || now - lo.last_action_ms >= eff_min_requote_ms {
                    for (oid, cloid) in lo.begin_cancel_all_side(side, false, true, now, 1200) {
                        extra_cancel_items.push((side, oid, cloid));
                    }
                }
                continue;
            }
            if (lo.last_action_ms > 0 && now - lo.last_action_ms < eff_min_requote_ms)
                || lo.has_pending_cancel()
            {
                continue;
            }
            let existing = lo.extras(side).to_vec();
            let mut used_existing = vec![false; existing.len()];
            let mut unmatched_targets: Vec<QuoteSideTarget> = Vec::new();
            for &t in targets {
                let mut best_match: Option<(usize, f64)> = None;
                for (i, r) in existing.iter().enumerate() {
                    if used_existing[i] || r.status != LiveSlotStatus::Open || r.reduce_only != t.reduce_only {
                        continue;
                    }
                    let px_bps = if t.price > 0.0 {
                        ((r.price - t.price).abs() / t.price) * 1e4
                    } else {
                        9999.0
                    };
                    let qty_diff = if t.qty > 0.0 {
                        (r.rem_qty - t.qty).abs() / t.qty
                    } else {
                        1.0
                    };
                    if px_bps <= outer_deadband && qty_diff <= 0.15 {
                        if best_match.map(|(_, d)| px_bps < d).unwrap_or(true) {
                            best_match = Some((i, px_bps));
                        }
                    }
                }
                if let Some((idx, _)) = best_match {
                    used_existing[idx] = true;
                } else {
                    unmatched_targets.push(t);
                }
            }
            let mut unmatched_existing: Vec<usize> = existing
                .iter()
                .enumerate()
                .filter(|(i, r)| !used_existing[*i] && r.status == LiveSlotStatus::Open)
                .map(|(i, _)| i)
                .collect();
            let pair_cnt = unmatched_existing.len().min(unmatched_targets.len());
            for p in 0..pair_cnt {
                let e_idx = unmatched_existing[p];
                let t = unmatched_targets[p];
                to_modify.push((side, Some(e_idx), t, existing[e_idx].clone(), adp.next_cloid()));
            }
            if unmatched_existing.len() > pair_cnt {
                let excess_idxs: Vec<usize> = unmatched_existing.drain(pair_cnt..).collect();
                for (oid, cloid) in lo.begin_cancel_extra_indices(side, &excess_idxs, now, 1200) {
                    extra_cancel_items.push((side, oid, cloid));
                }
            }
            for &t in &unmatched_targets[pair_cnt..] {
                to_place.push((side, true, t, adp.next_cloid()));
            }
        }

        if !extra_cancel_items.is_empty() {
            let (sent, _) = cancel_live_items(adp, &meta.symbol, lo, extra_cancel_items, now).await;
            if sent {
                if let Some(l) = ledgers.get_mut(key) {
                    l.sim_requests += 1;
                }
            }
        }

        if !to_modify.is_empty() {
            let reqs: Vec<ModifyOrderReq> = to_modify
                .iter()
                .map(|(side, _eidx, t, old, nc)| ModifyOrderReq {
                    symbol: meta.symbol.clone(),
                    order_id: old.order_id.clone(),
                    old_client_order_id: old.cloid.clone(),
                    new_client_order_id: nc.clone(),
                    side: *side,
                    new_price: t.price,
                    new_qty: t.qty,
                    reduce_only: t.reduce_only,
                })
                .collect();
            let outs = adp.batch_modify_maker(reqs).await;
            lo.last_action_ms = now;
            if let Some(l) = ledgers.get_mut(key) {
                l.sim_requests += 1;
            }
            let mut rejected_modify_cancels: Vec<(Side, String, String)> = Vec::new();
            for ((side, eidx, t, old, nc), out) in to_modify.into_iter().zip(outs.into_iter()) {
                match out.status {
                    OrderStatus::Open => {
                        let rec = LiveRestingOrder::new_open(
                            out.order_id.unwrap_or_default(),
                            nc,
                            side,
                            t.price,
                            t.qty,
                            t.reduce_only,
                        );
                        if eidx.is_none() {
                            *lo.slot_mut(side) = Some(rec);
                        } else if let Some(pos_i) = lo
                            .extras(side)
                            .iter()
                            .position(|o| o.matches_id(&old.order_id, &old.cloid))
                        {
                            lo.extras_mut(side)[pos_i] = rec;
                        } else {
                            lo.extras_mut(side).push(rec);
                        }
                    }
                    OrderStatus::WouldCross => {
                        if let Some(l) = ledgers.get_mut(key) {
                            l.alo_rejections += 1;
                        }
                        lo.needs_reconcile = true;
                    }
                    OrderStatus::Rejected => {
                        let err_msg = out.err.as_deref().unwrap_or("unknown");
                        warn!(
                            "[hl-mm] LIVE modify rejected {} {:?} oid={} px={:.5} qty={:.4} ro={}: {}",
                            meta.symbol, side, old.order_id, t.price, t.qty, t.reduce_only, err_msg
                        );
                        let err_lo = err_msg.to_ascii_lowercase();
                        let already_gone = err_lo.contains("never placed")
                            || err_lo.contains("already canceled")
                            || err_lo.contains("filled");
                        if !already_gone {
                            if eidx.is_none() {
                                if let Some((oid, cloid)) = lo.begin_cancel(side, now, 1200) {
                                    rejected_modify_cancels.push((side, oid, cloid));
                                }
                            } else if let Some(pos_i) = lo
                                .extras(side)
                                .iter()
                                .position(|o| o.matches_id(&old.order_id, &old.cloid))
                            {
                                for (oid, cloid) in lo.begin_cancel_extra_indices(side, &[pos_i], now, 1200) {
                                    rejected_modify_cancels.push((side, oid, cloid));
                                }
                            }
                        }
                        lo.needs_reconcile = true;
                    }
                    _ => {
                        warn!(
                            "[hl-mm] LIVE modify unknown status {:?} {} {:?} oid={}: {}",
                            out.status,
                            meta.symbol,
                            side,
                            old.order_id,
                            out.err.as_deref().unwrap_or("")
                        );
                        lo.needs_reconcile = true;
                    }
                }
            }
            if !rejected_modify_cancels.is_empty() {
                let (sent, _) = cancel_live_items(adp, &meta.symbol, lo, rejected_modify_cancels, now).await;
                if sent {
                    if let Some(l) = ledgers.get_mut(key) {
                        l.sim_requests += 1;
                    }
                }
            }
        }

        if !to_place.is_empty() {
            let reqs: Vec<MakerOrderReq> = to_place
                .iter()
                .map(|(side, _is_extra, t, cl)| MakerOrderReq {
                    symbol: meta.symbol.clone(),
                    side: *side,
                    price: t.price,
                    qty: t.qty,
                    reduce_only: t.reduce_only,
                    client_order_id: cl.clone(),
                })
                .collect();
            let outs = adp.batch_place_maker_alo(reqs).await;
            lo.last_action_ms = now;
            if let Some(l) = ledgers.get_mut(key) {
                l.sim_requests += 1;
            }
            for ((side, is_extra, t, cl), out) in to_place.into_iter().zip(outs.into_iter()) {
                if out.status == OrderStatus::Open {
                    let rec = LiveRestingOrder::new_open(
                        out.order_id.unwrap_or_default(),
                        cl,
                        side,
                        t.price,
                        t.qty,
                        t.reduce_only,
                    );
                    if !is_extra {
                        *lo.slot_mut(side) = Some(rec);
                    } else {
                        lo.extras_mut(side).push(rec);
                    }
                } else if out.status == OrderStatus::WouldCross {
                    if let Some(l) = ledgers.get_mut(key) {
                        l.alo_rejections += 1;
                    }
                } else if out.status == OrderStatus::Rejected {
                    warn!(
                        "[hl-mm] LIVE place rejected {} {:?} px={:.5} qty={:.4} ro={}: {}",
                        meta.symbol,
                        side,
                        t.price,
                        t.qty,
                        t.reduce_only,
                        out.err.as_deref().unwrap_or("unknown")
                    );
                } else if out.status == OrderStatus::Unknown {
                    lo.needs_reconcile = true;
                }
            }
        }

        if let Some(l) = ledgers.get_mut(key) {
            l.quote_bid = lo.bid.as_ref().map(|o| o.price);
            l.quote_ask = lo.ask.as_ref().map(|o| o.price);
        }
    }

    let build_snapshot = |now: i64,
                          ledgers: &HashMap<String, SymbolLedger>,
                          quota: &QuotaState,
                          daily_pnl: f64,
                          max_dd: f64,
                          daily_halted: bool,
                          halt_reason: &Option<String>|
     -> MmStateSnapshot {
        let mut syms: Vec<SymbolSnapshotJson> = Vec::with_capacity(ledgers.len());
        let mut all_holds: Vec<f64> = Vec::new();
        let mut tot_rpnl = 0.0;
        let mut tot_upnl = 0.0;
        let mut tot_exec_upnl = 0.0;
        let mut tot_fees = 0.0;
        let mut tot_vol = 0.0;
        let mut tot_fills = 0u64;
        let mut tot_maker = 0u64;
        let mut tot_taker = 0u64;
        let mut tot_rt = 0u64;
        let mut tot_wins = 0u64;
        let mut tot_cyc = 0u64;
        let mut tot_win_cyc = 0u64;
        let mut tot_fast_15s = 0u64;
        let mut tot_cyc_net = 0.0;
        let mut best_single_cyc = 0.0f64;
        let mut tot_cyc_opened = 0.0;
        let mut tot_cyc_closed_15s = 0.0;
        let mut tot_gross = 0.0;
        let mut tot_reqs = 0u64;
        let mut tot_toxic = 0u64;
        let mut tot_alo_rej = 0u64;
        let mut tot_cancel_race = 0u64;
        let mut tot_through = 0u64;
        let mut tot_queue = 0u64;
        let mut m5_s = 0.0; let mut m5_c = 0u64;
        let mut m15_s = 0.0; let mut m15_c = 0u64;
        let mut m60_s = 0.0; let mut m60_c = 0u64;
        let mut om5_s = 0.0; let mut om5_c = 0u64;
        let mut om15_s = 0.0; let mut om15_c = 0u64;
        let mut om60_s = 0.0; let mut om60_c = 0u64;

        let mut keys: Vec<&String> = ledgers.keys().collect();
        keys.sort();
        for k in keys {
            let l = &ledgers[k];
            let upnl = l.unrealized_pnl_usd();
            let exec_upnl = l.unrealized_exec_pnl_usd();
            let net = l.realized_pnl_usd + upnl - l.fees_usd;
            let exec_net = l.realized_pnl_usd + exec_upnl - l.fees_usd;
            let not = (l.qty * l.last_maker_mid).abs();
            let hold_sec = if l.qty.abs() > 1e-12 && l.open_ts_ms > 0 {
                ((now - l.open_ts_ms).max(0) as f64) / 1000.0
            } else {
                0.0
            };
            let (p50, p95) = l.hold_percentiles();
            if !l.cycle_hold_secs.is_empty() {
                all_holds.extend(l.cycle_hold_secs.iter().copied());
            } else {
                all_holds.extend(l.hold_secs.iter().copied());
            }

            tot_rpnl += l.realized_pnl_usd;
            tot_upnl += upnl;
            tot_exec_upnl += exec_upnl;
            tot_fees += l.fees_usd;
            tot_vol += l.volume_usd;
            tot_fills += l.fill_count;
            tot_maker += l.maker_fills;
            tot_taker += l.taker_fills;
            tot_rt += l.roundtrips;
            tot_wins += l.win_roundtrips;
            tot_cyc += l.completed_cycles;
            tot_win_cyc += l.win_cycles;
            tot_fast_15s += l.fast_15s_cycles;
            tot_cyc_net += l.completed_cycles_net_pnl_usd;
            best_single_cyc = best_single_cyc.max(l.max_single_cycle_profit_usd);
            tot_cyc_opened += l.cycle_opened_notional_total_usd;
            tot_cyc_closed_15s += l.cycle_closed_15s_notional_total_usd;
            tot_gross += not;
            tot_reqs += l.sim_requests;
            tot_toxic += l.toxic_pulls;
            tot_alo_rej += l.alo_rejections;
            tot_cancel_race += l.cancel_race_fills;
            tot_through += l.trade_through_fills;
            tot_queue += l.queue_fills;
            m5_s += l.markout.sum_5s_bps; m5_c += l.markout.cnt_5s;
            m15_s += l.markout.sum_15s_bps; m15_c += l.markout.cnt_15s;
            m60_s += l.markout.sum_60s_bps; m60_c += l.markout.cnt_60s;
            om5_s += l.markout.open_sum_5s_bps; om5_c += l.markout.open_cnt_5s;
            om15_s += l.markout.open_sum_15s_bps; om15_c += l.markout.open_cnt_15s;
            om60_s += l.markout.open_sum_60s_bps; om60_c += l.markout.open_cnt_60s;

            syms.push(SymbolSnapshotJson {
                key: k.clone(),
                symbol: l.symbol.clone(),
                track: l.track.as_str().to_string(),
                maker_venue: l.maker_venue.clone(),
                leader_venue: l.leader_venue.clone(),
                qty: l.qty,
                notional_usd: not,
                avg_entry_px: l.avg_entry_px,
                hold_sec,
                maker_bid: l.last_maker_bid,
                maker_ask: l.last_maker_ask,
                spread_bps: l.last_spread_bps,
                leader_mid: l.last_leader_mid,
                fair_px: l.last_fair_px,
                basis_bps: l.last_basis_bps,
                vol_bps: l.last_vol_bps,
                quote_bid: l.quote_bid,
                quote_ask: l.quote_ask,
                status: l.status_note.clone(),
                fill_count: l.fill_count,
                maker_fills: l.maker_fills,
                taker_fills: l.taker_fills,
                roundtrips: l.roundtrips,
                win_rate_pct: if l.roundtrips > 0 { (l.win_roundtrips as f64 / l.roundtrips as f64) * 100.0 } else { 0.0 },
                completed_cycles: l.completed_cycles,
                win_cycles: l.win_cycles,
                cycle_win_rate_pct: if l.completed_cycles > 0 { (l.win_cycles as f64 / l.completed_cycles as f64) * 100.0 } else { 0.0 },
                fast_15s_cycles: l.fast_15s_cycles,
                completed_cycles_net_pnl_usd: l.completed_cycles_net_pnl_usd,
                volume_usd: l.volume_usd,
                realized_pnl_usd: l.realized_pnl_usd,
                unrealized_pnl_usd: upnl,
                unrealized_exec_pnl_usd: exec_upnl,
                fees_usd: l.fees_usd,
                net_pnl_usd: net,
                exec_net_pnl_usd: exec_net,
                markout_5s_bps: l.markout.mean_5s(),
                markout_15s_bps: l.markout.mean_15s(),
                markout_60s_bps: l.markout.mean_60s(),
                open_markout_5s_bps: l.markout.open_mean_5s(),
                open_markout_15s_bps: l.markout.open_mean_15s(),
                open_markout_60s_bps: l.markout.open_mean_60s(),
                hold_p50_sec: p50,
                hold_p95_sec: p95,
                sim_requests: l.sim_requests,
                toxic_pulls: l.toxic_pulls,
                trades_seen: l.trades_seen,
                alo_rejections: l.alo_rejections,
                cancel_race_fills: l.cancel_race_fills,
            });
        }

        let summarize_track = |tk: TrackKind| -> TrackSummaryJson {
            let mut loaded = 0usize;
            let mut quoting = 0usize;
            let mut fills = 0u64;
            let mut mf = 0u64;
            let mut cyc = 0u64;
            let mut wcyc = 0u64;
            let mut f15 = 0u64;
            let mut cyc_net = 0.0;
            let mut vol = 0.0;
            let mut rpnl = 0.0;
            let mut upnl = 0.0;
            let mut exec_upnl = 0.0;
            let mut fees = 0.0;
            let mut gross = 0.0;
            let mut reqs = 0u64;
            let mut s5 = 0.0; let mut c5 = 0u64;
            let mut s15 = 0.0; let mut c15 = 0u64;
            let mut s60 = 0.0; let mut c60 = 0u64;
            let mut os5 = 0.0; let mut oc5 = 0u64;
            let mut os15 = 0.0; let mut oc15 = 0u64;
            let mut os60 = 0.0; let mut oc60 = 0u64;
            for l in ledgers.values().filter(|x| x.track == tk) {
                loaded += 1;
                if l.quote_bid.is_some() || l.quote_ask.is_some() {
                    quoting += 1;
                }
                fills += l.fill_count;
                mf += l.maker_fills;
                cyc += l.completed_cycles;
                wcyc += l.win_cycles;
                f15 += l.fast_15s_cycles;
                cyc_net += l.completed_cycles_net_pnl_usd;
                vol += l.volume_usd;
                rpnl += l.realized_pnl_usd;
                upnl += l.unrealized_pnl_usd();
                exec_upnl += l.unrealized_exec_pnl_usd();
                fees += l.fees_usd;
                gross += (l.qty * l.last_maker_mid).abs();
                reqs += l.sim_requests;
                s5 += l.markout.sum_5s_bps; c5 += l.markout.cnt_5s;
                s15 += l.markout.sum_15s_bps; c15 += l.markout.cnt_15s;
                s60 += l.markout.sum_60s_bps; c60 += l.markout.cnt_60s;
                os5 += l.markout.open_sum_5s_bps; oc5 += l.markout.open_cnt_5s;
                os15 += l.markout.open_sum_15s_bps; oc15 += l.markout.open_cnt_15s;
                os60 += l.markout.open_sum_60s_bps; oc60 += l.markout.open_cnt_60s;
            }
            TrackSummaryJson {
                track: tk.as_str().to_string(),
                symbols_loaded: loaded,
                symbols_quoting: quoting,
                fills,
                maker_ratio_pct: if fills > 0 { (mf as f64 / fills as f64) * 100.0 } else { 100.0 },
                completed_cycles: cyc,
                win_cycles: wcyc,
                fast_15s_cycles: f15,
                completed_cycles_net_pnl_usd: cyc_net,
                volume_usd: vol,
                realized_pnl_usd: rpnl,
                unrealized_pnl_usd: upnl,
                fees_usd: fees,
                net_pnl_usd: rpnl + upnl - fees,
                exec_net_pnl_usd: rpnl + exec_upnl - fees,
                gross_notional_usd: gross,
                markout_5s_bps: if c5 > 0 { s5 / c5 as f64 } else { 0.0 },
                markout_15s_bps: if c15 > 0 { s15 / c15 as f64 } else { 0.0 },
                markout_60s_bps: if c60 > 0 { s60 / c60 as f64 } else { 0.0 },
                open_markout_5s_bps: if oc5 > 0 { os5 / oc5 as f64 } else { 0.0 },
                open_markout_15s_bps: if oc15 > 0 { os15 / oc15 as f64 } else { 0.0 },
                open_markout_60s_bps: if oc60 > 0 { os60 / oc60 as f64 } else { 0.0 },
                sim_requests: reqs,
                reqs_per_dollar_vol: if vol > 1.0 { reqs as f64 / vol } else { 0.0 },
            }
        };

        let tracks = vec![
            summarize_track(TrackKind::IoMaker),
            summarize_track(TrackKind::IoGrid),
            summarize_track(TrackKind::AltSpike),
            summarize_track(TrackKind::XyzSpike),
            summarize_track(TrackKind::ArcusSpike),
            summarize_track(TrackKind::BulkMaker),
        ];

        all_holds.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let (hp50, hp95) = if all_holds.is_empty() {
            (0.0, 0.0)
        } else {
            (
                all_holds[all_holds.len() / 2],
                all_holds[((all_holds.len() as f64 * 0.95) as usize).min(all_holds.len() - 1)],
            )
        };

        let session_net = tot_rpnl + tot_upnl - tot_fees;
        let session_exec_net = tot_rpnl + tot_exec_upnl - tot_fees;
        let cur_equity = equity_cash_base + session_net;
        let cur_exec_equity = equity_cash_base + session_exec_net;
        let total_net = cur_equity - initial_capital;
        let total_exec_net = cur_exec_equity - initial_capital;
        let usage_pct = if quota.hl_cap > 0 {
            (quota.hl_used as f64 / quota.hl_cap as f64) * 100.0
        } else {
            0.0
        };

        MmStateSnapshot {
            mode: mode_str.to_string(),
            updated_ts_ms: now,
            started_ts_ms,
            uptime_sec: (now - started_ts_ms) / 1000,
            capital_usd: initial_capital,
            equity_usd: cur_equity,
            total_net_pnl_usd: total_net,
            total_exec_net_pnl_usd: total_exec_net,
            daily_net_pnl_usd: daily_pnl,
            max_drawdown_usd: max_dd,
            daily_halted,
            halt_reason: halt_reason.clone(),
            total_realized_pnl_usd: tot_rpnl,
            total_unrealized_pnl_usd: tot_upnl,
            total_fees_usd: tot_fees,
            total_volume_usd: tot_vol,
            total_fills: tot_fills,
            total_maker_fills: tot_maker,
            total_taker_fills: tot_taker,
            total_roundtrips: tot_rt,
            win_rate_pct: if tot_rt > 0 { (tot_wins as f64 / tot_rt as f64) * 100.0 } else { 0.0 },
            total_completed_cycles: tot_cyc,
            total_win_cycles: tot_win_cyc,
            cycle_win_rate_pct: if tot_cyc > 0 { (tot_win_cyc as f64 / tot_cyc as f64) * 100.0 } else { 0.0 },
            fast_15s_cycles: tot_fast_15s,
            closed_15s_notional_pct: if tot_cyc_opened > 0.0 { (tot_cyc_closed_15s / tot_cyc_opened) * 100.0 } else { 0.0 },
            completed_cycles_net_pnl_usd: tot_cyc_net,
            net_pnl_ex_best_cycle_usd: tot_cyc_net - best_single_cyc,
            max_single_cycle_profit_usd: best_single_cyc,
            total_gross_notional_usd: tot_gross,
            overall_markout_5s_bps: if m5_c > 0 { m5_s / m5_c as f64 } else { 0.0 },
            overall_markout_15s_bps: if m15_c > 0 { m15_s / m15_c as f64 } else { 0.0 },
            overall_markout_60s_bps: if m60_c > 0 { m60_s / m60_c as f64 } else { 0.0 },
            open_markout_5s_bps: if om5_c > 0 { om5_s / om5_c as f64 } else { 0.0 },
            open_markout_15s_bps: if om15_c > 0 { om15_s / om15_c as f64 } else { 0.0 },
            open_markout_60s_bps: if om60_c > 0 { om60_s / om60_c as f64 } else { 0.0 },
            hold_p50_sec: hp50,
            hold_p95_sec: hp95,
            total_toxic_pulls: tot_toxic,
            total_alo_rejections: tot_alo_rej,
            total_cancel_race_fills: tot_cancel_race,
            total_trade_through_fills: tot_through,
            total_queue_fills: tot_queue,
            quota: QuotaSnapshotJson {
                live_polled: quota.live_polled,
                hl_used: quota.hl_used,
                hl_cap: quota.hl_cap,
                hl_cum_vlm_usd: quota.hl_cum_vlm_usd,
                usage_pct,
                throttled: quota.throttled,
                paused_entries: quota.paused_entries,
                session_requests: tot_reqs,
                session_reqs_per_dollar_vol: if tot_vol > 1.0 { tot_reqs as f64 / tot_vol } else { 0.0 },
            },
            tracks,
            symbols: syms,
        }
    };

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("[hl-mm] SIGINT received — shutting down cleanly");
                break;
            }
            _ = sigterm.recv() => {
                info!("[hl-mm] SIGTERM received — shutting down cleanly");
                break;
            }
            Some(ev) = market_rx.recv() => {
                let now = now_ms();
                match ev {
                    MarketEvent::BookUpdated { venue, symbol, .. } => {
                        if let Some(rec) = tape_recorder.as_mut() {
                            if let Some(bbo) = books.read().get(&(venue, symbol.clone())).and_then(|b| b.bbo()) {
                                rec.record_bbo(venue, &symbol, &bbo, now);
                            }
                        }
                        if let Some(mapped_keys) = leader_to_keys.get(&(venue, symbol.clone())).cloned() {
                            let l_mid = books
                                .read()
                                .get(&(venue, symbol.clone()))
                                .and_then(|b| b.bbo())
                                .map(|b| b.microprice);
                            if let Some(lm) = l_mid {
                                for k in mapped_keys {
                                    if let Some(meta) = symbol_metas.get(&k) {
                                        let tcfg = track_cfg(&cfg, meta.track);
                                        let m_mid = books
                                            .read()
                                            .get(&(meta.maker_venue, meta.symbol.clone()))
                                            .and_then(|bk| bk.bbo())
                                            .map(|x| x.mid);
                                        if let Some(sig) = signals.get_mut(&k) {
                                            let jump = sig.on_leader_tick(lm, now, tcfg);
                                            if let Some(mm) = m_mid {
                                                sig.on_leader_lag_check(mm, lm, jump, now, tcfg);
                                            }
                                        }
                                        evaluate_symbol(
                                            &k, now, is_live, mode_str, &cfg, meta, &books, &specs,
                                            &io_adapter, &hl_main_adapter, &xyz_adapter, &oms_guard,
                                            &mut ledgers, &mut signals, &mut shadow_orders,
                                            &mut live_orders, &mut markouts, &quota, daily_halted, &fills_path,
                                        ).await;
                                    }
                                }
                            }
                        }
                        let mk = sym_key(venue, &symbol);
                        if let Some(meta) = symbol_metas.get(&mk).cloned() {
                            let tcfg = track_cfg(&cfg, meta.track);
                            match &meta.leader {
                                Some((lv, lsym)) => {
                                    let (m_mid, l_mid) = {
                                        let b = books.read();
                                        let mm = b.get(&(meta.maker_venue, meta.symbol.clone())).and_then(|bk| bk.bbo()).map(|x| x.mid);
                                        let lm = b.get(&(*lv, lsym.clone())).and_then(|bk| bk.bbo()).map(|x| x.microprice);
                                        (mm, lm)
                                    };
                                    if let (Some(mm), Some(lm)) = (m_mid, l_mid) {
                                        if let Some(sig) = signals.get_mut(&mk) {
                                            let pre_fair = if sig.ratio_init { lm * sig.effective_ratio() } else { mm };
                                            sig.on_maker_tick(mm, pre_fair, now, true, tcfg);
                                            sig.update_ratio(mm, lm, now, tcfg);
                                        }
                                    }
                                }
                                None => {
                                    let m_mid = books
                                        .read()
                                        .get(&(meta.maker_venue, meta.symbol.clone()))
                                        .and_then(|bk| bk.bbo())
                                        .map(|x| x.mid);
                                    if let Some(mm) = m_mid {
                                        if let Some(sig) = signals.get_mut(&mk) {
                                            let pre_fair = sig.self_fair_px();
                                            sig.on_maker_tick(mm, pre_fair, now, false, tcfg);
                                            sig.on_self_mid_tick(mm, now, tcfg);
                                        }
                                    }
                                }
                            }
                            evaluate_symbol(
                                &mk, now, is_live, mode_str, &cfg, &meta, &books, &specs,
                                &io_adapter, &hl_main_adapter, &xyz_adapter, &oms_guard,
                                &mut ledgers, &mut signals, &mut shadow_orders,
                                &mut live_orders, &mut markouts, &quota, daily_halted, &fills_path,
                            ).await;
                        }
                    }
                    MarketEvent::Trade { venue, symbol, side, price, qty, ts_ms, .. } => {
                        if ts_ms < started_ts_ms + 2_000 || now - ts_ms > 5_000 {
                            continue;
                        }
                        if let Some(rec) = tape_recorder.as_mut() {
                            // Use local wall-clock `now` consistent with `record_bbo` so recorded tape
                            // stays chronologically monotonic instead of lagging by exchange RTT.
                            rec.record_trade(venue, &symbol, side, price, qty, now);
                        }
                        let mk = sym_key(venue, &symbol);
                        if let Some(meta) = symbol_metas.get(&mk).cloned() {
                            if let Some(l) = ledgers.get_mut(&mk) {
                                l.trades_seen += 1;
                            }
                            if !is_live {
                                let Some(spec) = specs.read().get(&(meta.maker_venue, meta.symbol.clone())).cloned() else {
                                    continue;
                                };
                                let position = ledgers.get(&mk).map_or(0.0, |l| l.qty);
                                let fills = shadow_orders
                                    .get_mut(&mk)
                                    .map(|so| {
                                        so.match_print_all(side, price, qty, ts_ms, now, &spec, position, &cfg.shadow)
                                    })
                                    .unwrap_or_default();
                                if !fills.is_empty() {
                                    let tcfg = track_cfg(&cfg, meta.track);
                                    for sf in fills {
                                        if let Some(sig) = signals.get_mut(&mk) {
                                            sig.record_fill_cooldown(sf.side, now, tcfg.post_fill_cooldown_ms);
                                        }
                                        if let Some(l) = ledgers.get_mut(&mk) {
                                            let is_open = l.is_opening_fill(sf.side);
                                            let (rpnl, fee_usd, hold_s) = l.apply_fill(
                                                sf.side, sf.price, sf.qty, sf.fee_bps, sf.is_taker, now,
                                            );
                                            match sf.trigger {
                                                "queue_fill" => l.queue_fills += 1,
                                                "trade_through" => l.trade_through_fills += 1,
                                                "cancel_race" => l.cancel_race_fills += 1,
                                                _ => {}
                                            }
                                            markouts.push(mk.clone(), sf.side, sf.price, now, is_open);
                                            let _ = append_jsonl(
                                                &fills_path,
                                                &FillLogRecord {
                                                    ts_ms: now,
                                                    mode: mode_str,
                                                    track: meta.track.as_str(),
                                                    symbol: &meta.symbol,
                                                    venue: meta.maker_venue.as_str(),
                                                    side: if sf.side == Side::Buy { "BUY" } else { "SELL" },
                                                    price: sf.price,
                                                    qty: sf.qty,
                                                    notional_usd: sf.price * sf.qty,
                                                    fee_bps: sf.fee_bps,
                                                    fee_usd,
                                                    is_taker: sf.is_taker,
                                                    trigger: sf.trigger,
                                                    rpnl_usd: rpnl,
                                                    hold_sec: hold_s,
                                                    pos_after: l.qty,
                                                },
                                            );
                                        }
                                    }
                                    evaluate_symbol(
                                        &mk, now, is_live, mode_str, &cfg, &meta, &books, &specs,
                                        &io_adapter, &hl_main_adapter, &xyz_adapter, &oms_guard,
                                        &mut ledgers, &mut signals, &mut shadow_orders,
                                        &mut live_orders, &mut markouts, &quota, daily_halted, &fills_path,
                                    ).await;
                                }
                            }
                        }
                    }
                    MarketEvent::StreamDown(v) => {
                        warn!("[hl-mm] market stream DOWN on {} — freezing & canceling affected orders!", v);
                        oms_guard.on_market_stream_down(v);
                        // Identify every maker venue affected directly OR as a dependent of leader `v`
                        let mut affected_makers: HashSet<VenueId> = HashSet::new();
                        if managed_syms_by_venue.contains_key(&v) {
                            affected_makers.insert(v);
                        }
                        for meta in symbol_metas.values() {
                            if meta.leader.as_ref().map(|(lv, _)| *lv == v).unwrap_or(false) {
                                affected_makers.insert(meta.maker_venue);
                            }
                        }
                        for mv in affected_makers {
                            if !is_live {
                                if let Some(syms) = managed_syms_by_venue.get(&mv) {
                                    for s in syms {
                                        let k = sym_key(mv, s);
                                        if let Some(so) = shadow_orders.get_mut(&k) {
                                            so.reset_flow();
                                            so.request_cancel(Side::Buy, now, cfg.shadow.cancel_latency_ms);
                                            so.request_cancel(Side::Sell, now, cfg.shadow.cancel_latency_ms);
                                        }
                                    }
                                }
                            } else if let (Some(adp), Some(syms)) = (
                                adapter_for_venue(mv, &io_adapter, &hl_main_adapter, &xyz_adapter),
                                managed_syms_by_venue.get(&mv),
                            ) {
                                if let Some(vh) = oms_guard.venues.get_mut(&mv) {
                                    vh.pending_cancel_all = true;
                                }
                                if emergency_cancel_managed_on_venue(mv, adp, syms, &mut live_orders, now).await {
                                    oms_guard.mark_cancel_all_verified(mv);
                                }
                            }
                        }
                    }
                    MarketEvent::StreamUp(v) => {
                        info!("[hl-mm] market stream UP on {}", v);
                        oms_guard.on_market_stream_up(v);
                        if is_live {
                            if let (Some(adp), Some(syms)) = (
                                adapter_for_venue(v, &io_adapter, &hl_main_adapter, &xyz_adapter),
                                managed_syms_by_venue.get(&v),
                            ) {
                                if oms_guard.venues.get(&v).map(|h| h.private_up && !h.pending_cancel_all).unwrap_or(false) {
                                    if let Err(e) = reconcile_live_venue(v, adp, syms, &mut oms_guard, &mut ledgers, &mut live_orders, now).await {
                                        warn!("[hl-mm] post-reconnect reconcile failed on {}: {:#}", v, e);
                                    }
                                }
                            }
                        }
                    }
                    MarketEvent::Funding(_) => {}
                }
            }
            Some(pev) = private_rx.recv() => {
                if !is_live {
                    continue;
                }
                let now = now_ms();
                match pev {
                    PrivateEvent::Fill(f) => {
                        if !f.trade_id.is_empty() && !oms_guard.deduper.insert_if_new(f.trade_id.clone()) {
                            continue;
                        }
                        let mk = sym_key(f.venue, &f.symbol);
                        if let Some(meta) = symbol_metas.get(&mk).cloned() {
                            let tcfg = track_cfg(&cfg, meta.track);
                            if let Some(sig) = signals.get_mut(&mk) {
                                sig.record_fill_cooldown(f.side, now, tcfg.post_fill_cooldown_ms);
                            }
                            let fill_qty = f.qty_delta.abs();
                            let fee_bps = if f.price * fill_qty > 0.0 {
                                (f.fee_usd / (f.price * fill_qty)) * 1e4
                            } else {
                                0.0
                            };
                            let min_base = specs
                                .read()
                                .get(&(meta.maker_venue, meta.symbol.clone()))
                                .map(|s| s.min_base)
                                .unwrap_or(1e-6);
                            if let Some(lo) = live_orders.get_mut(&mk) {
                                let matched = lo.apply_fill_event(&f, min_base);
                                if !matched {
                                    warn!("[hl-mm] LIVE unmatched/late fill {} {:?} oid={} cloid={} qty={} -> flagging orders reconcile", mk, f.side, f.order_id, f.client_order_id, fill_qty);
                                    lo.needs_reconcile = true;
                                }
                            }
                            if !oms_guard.should_apply_fill_to_ledger(f.venue, f.recv_ts_us) {
                                warn!(
                                    "[hl-mm] LIVE skipping already-reconciled buffered fill {} trade_id={} recv_us={}",
                                    mk, f.trade_id, f.recv_ts_us
                                );
                                continue;
                            }
                            if let Some(l) = ledgers.get_mut(&mk) {
                                let is_open = l.is_opening_fill(f.side);
                                let (rpnl, fee_usd, hold_s) = l.apply_fill(
                                    f.side, f.price, fill_qty, fee_bps, !f.is_maker, now,
                                );
                                markouts.push(mk.clone(), f.side, f.price, now, is_open);
                                let _ = append_jsonl(
                                    &fills_path,
                                    &FillLogRecord {
                                        ts_ms: now,
                                        mode: mode_str,
                                        track: meta.track.as_str(),
                                        symbol: &meta.symbol,
                                        venue: meta.maker_venue.as_str(),
                                        side: if f.side == Side::Buy { "BUY" } else { "SELL" },
                                        price: f.price,
                                        qty: fill_qty,
                                        notional_usd: f.price * fill_qty,
                                        fee_bps,
                                        fee_usd,
                                        is_taker: !f.is_maker,
                                        trigger: if f.is_maker { "live_maker" } else { "live_taker" },
                                        rpnl_usd: rpnl,
                                        hold_sec: hold_s,
                                        pos_after: l.qty,
                                    },
                                );
                            }
                            evaluate_symbol(
                                &mk, now, is_live, mode_str, &cfg, &meta, &books, &specs,
                                &io_adapter, &hl_main_adapter, &xyz_adapter, &oms_guard,
                                &mut ledgers, &mut signals, &mut shadow_orders,
                                &mut live_orders, &mut markouts, &quota, daily_halted, &fills_path,
                            ).await;
                        }
                    }
                    PrivateEvent::OrderUpdate(ou) => {
                        let mk = sym_key(ou.venue, &ou.symbol);
                        let min_base = specs
                            .read()
                            .get(&(ou.venue, ou.symbol.clone()))
                            .map(|s| s.min_base)
                            .unwrap_or(1e-6);
                        if let Some(lo) = live_orders.get_mut(&mk) {
                            lo.apply_order_update(&ou, min_base);
                        }
                    }
                    PrivateEvent::StreamReady(v) => {
                        info!("[hl-mm] private stream READY on {} — running reconcile", v);
                        oms_guard.on_private_stream_ready(v);
                        if let (Some(adp), Some(syms)) = (
                            adapter_for_venue(v, &io_adapter, &hl_main_adapter, &xyz_adapter),
                            managed_syms_by_venue.get(&v),
                        ) {
                            if oms_guard.venues.get(&v).map(|h| h.pending_cancel_all).unwrap_or(false) {
                                if emergency_cancel_managed_on_venue(v, adp, syms, &mut live_orders, now).await {
                                    oms_guard.mark_cancel_all_verified(v);
                                }
                            }
                            if let Err(e) = reconcile_live_venue(v, adp, syms, &mut oms_guard, &mut ledgers, &mut live_orders, now).await {
                                warn!("[hl-mm] private ready reconcile failed on {}: {:#}", v, e);
                            }
                        }
                    }
                    PrivateEvent::StreamDown(v) => {
                        warn!("[hl-mm] private stream DOWN on {} — freezing & emergency canceling ALL orders!", v);
                        oms_guard.on_private_stream_down(v);
                        if let (Some(adp), Some(syms)) = (
                            adapter_for_venue(v, &io_adapter, &hl_main_adapter, &xyz_adapter),
                            managed_syms_by_venue.get(&v),
                        ) {
                            if emergency_cancel_managed_on_venue(v, adp, syms, &mut live_orders, now).await {
                                oms_guard.mark_cancel_all_verified(v);
                            }
                        }
                    }
                }
            }
            _ = watchdog_iv.tick() => {
                let now = now_ms();
                let completed = markouts.poll(now, |k| ledgers.get(k).map(|l| l.last_maker_mid));
                for (k, horizon, bps, is_open) in completed {
                    if let Some(l) = ledgers.get_mut(&k) {
                        l.markout.record(horizon, bps, is_open);
                        if horizon == 15 {
                            if let Some(sig) = signals.get_mut(&k) {
                                sig.record_markout_15s(bps);
                            }
                        }
                    }
                }
                let session_net: f64 = ledgers.values().map(|l| l.net_pnl_usd()).sum();
                let cur_equity = equity_cash_base + session_net;
                if cur_equity > peak_equity_usd {
                    peak_equity_usd = cur_equity;
                }
                let dd = peak_equity_usd - cur_equity;
                if dd > max_drawdown_usd {
                    max_drawdown_usd = dd;
                }
                let today = cst_day_key(now);
                if today != cur_day {
                    cur_day = today;
                    day_start_equity = cur_equity;
                    daily_halted = false;
                    halt_reason = None;
                }
                let daily_pnl = cur_equity - day_start_equity;
                if !daily_halted && daily_pnl <= -cfg.risk.max_daily_loss_usd {
                    daily_halted = true;
                    halt_reason = Some(format!(
                        "Daily loss ${:.2} exceeded breaker -${:.2}",
                        daily_pnl, cfg.risk.max_daily_loss_usd
                    ));
                    error!("[hl-mm] DAILY BREAKER TRIGGERED: {}", halt_reason.as_deref().unwrap_or(""));
                }

                // In LIVE mode: retry pending emergency cancels & venue/order reconciliations WITH backoff
                // so a 250ms watchdog never causes REST storms or races WS fills!
                if is_live {
                    let venues_list: Vec<VenueId> = managed_syms_by_venue.keys().copied().collect();
                    for v in venues_list {
                        let needs_cancel = oms_guard.venues.get(&v).map(|h| h.pending_cancel_all).unwrap_or(false);
                        let needs_full_rec = oms_guard
                            .venues
                            .get(&v)
                            .map(|h| h.market_up && h.private_up && !h.reconciled && !h.pending_cancel_all)
                            .unwrap_or(false);
                        let needs_orders_rec = !needs_full_rec
                            && oms_guard.venues.get(&v).map(|h| h.reconciled).unwrap_or(false)
                            && live_orders.iter().any(|(k, lo)| {
                                symbol_metas.get(k).map(|m| m.maker_venue == v).unwrap_or(false)
                                    && (lo.needs_reconcile || lo.has_pending_cancel())
                            });
                        if let (Some(adp), Some(syms)) = (
                            adapter_for_venue(v, &io_adapter, &hl_main_adapter, &xyz_adapter),
                            managed_syms_by_venue.get(&v),
                        ) {
                            if needs_cancel {
                                if oms_guard.can_attempt_cancel_all(v, now, 1_500) {
                                    oms_guard.mark_cancel_all_attempt(v, now);
                                    if emergency_cancel_managed_on_venue(v, adp, syms, &mut live_orders, now).await {
                                        oms_guard.mark_cancel_all_verified(v);
                                    }
                                }
                            } else if needs_full_rec {
                                if oms_guard.can_attempt_reconcile(v, now, 2_000) {
                                    oms_guard.mark_reconcile_attempt(v, now);
                                    if let Err(e) = reconcile_live_venue(v, adp, syms, &mut oms_guard, &mut ledgers, &mut live_orders, now).await {
                                        warn!("[hl-mm] watchdog full reconcile failed on {}: {:#}", v, e);
                                    }
                                }
                            } else if needs_orders_rec {
                                if oms_guard.can_attempt_reconcile(v, now, 2_000) {
                                    oms_guard.mark_reconcile_attempt(v, now);
                                    if let Err(e) = reconcile_live_orders_only(v, adp, syms, &mut oms_guard, &mut live_orders).await {
                                        warn!("[hl-mm] watchdog orders-only reconcile failed on {}: {:#}", v, e);
                                    }
                                }
                            }
                        }
                    }
                }

                // Watchdog sweeps ALL symbols with open inventory OR resting orders (including flat symbols!)
                let sweep_keys: Vec<String> = symbol_metas
                    .keys()
                    .filter(|k| {
                        let has_inv = ledgers.get(*k).map(|l| l.qty.abs() > 1e-12).unwrap_or(false);
                        let has_ord = if is_live {
                            live_orders.get(*k).map(|o| o.has_any()).unwrap_or(false)
                        } else {
                            shadow_orders.get(*k).map(|o| o.bid.is_some() || o.ask.is_some()).unwrap_or(false)
                        };
                        has_inv || has_ord
                    })
                    .cloned()
                    .collect();
                for k in sweep_keys {
                    if let Some(meta) = symbol_metas.get(&k).cloned() {
                        evaluate_symbol(
                            &k, now, is_live, mode_str, &cfg, &meta, &books, &specs,
                            &io_adapter, &hl_main_adapter, &xyz_adapter, &oms_guard,
                            &mut ledgers, &mut signals, &mut shadow_orders,
                            &mut live_orders, &mut markouts, &quota, daily_halted, &fills_path,
                        ).await;
                    }
                }
            }
            _ = quota_iv.tick() => {
                if is_live {
                    let probe = io_adapter.as_ref().or(hl_main_adapter.as_ref()).or(xyz_adapter.as_ref());
                    if let Some(adp) = probe {
                        if let Ok((used, cap, cum_vlm)) = adp.fetch_user_rate_limit().await {
                            quota.live_polled = true;
                            quota.hl_used = used;
                            quota.hl_cap = cap;
                            quota.hl_cum_vlm_usd = cum_vlm;
                            let ratio = if cap > 0 { used as f64 / cap as f64 } else { 0.0 };
                            quota.throttled = ratio >= cfg.quota.soft_usage_pct;
                            quota.paused_entries = cap > 0 && used + cfg.quota.hard_reserve_requests >= cap;
                        }
                    }
                }
            }
            _ = flush_iv.tick() => {
                let now = now_ms();
                let session_net: f64 = ledgers.values().map(|l| l.net_pnl_usd()).sum();
                let daily_pnl = (equity_cash_base + session_net) - day_start_equity;
                let snap = build_snapshot(now, &ledgers, &quota, daily_pnl, max_drawdown_usd, daily_halted, &halt_reason);
                if let Err(e) = write_json_atomic(&state_path, &snap) {
                    warn!("[hl-mm] failed writing {}: {}", state_path.display(), e);
                }
            }
            _ = equity_iv.tick() => {
                let now = now_ms();
                let session_net: f64 = ledgers.values().map(|l| l.net_pnl_usd()).sum();
                let session_exec_net: f64 = ledgers.values().map(|l| l.exec_net_pnl_usd()).sum();
                let cur_equity = equity_cash_base + session_net;
                let total_net = cur_equity - initial_capital;
                let total_exec_net = (equity_cash_base + session_exec_net) - initial_capital;
                let daily_pnl = cur_equity - day_start_equity;
                let total_vol: f64 = ledgers.values().map(|l| l.volume_usd).sum();
                let total_fills: u64 = ledgers.values().map(|l| l.fill_count).sum();
                let total_cycles: u64 = ledgers.values().map(|l| l.completed_cycles).sum();
                let total_gross: f64 = ledgers.values().map(|l| (l.qty * l.last_maker_mid).abs()).sum();
                let io_pnl: f64 = ledgers.values().filter(|l| l.track == TrackKind::IoMaker).map(|l| l.net_pnl_usd()).sum();
                let io_grid_pnl: f64 = ledgers.values().filter(|l| l.track == TrackKind::IoGrid).map(|l| l.net_pnl_usd()).sum();
                let alt_pnl: f64 = ledgers.values().filter(|l| l.track == TrackKind::AltSpike).map(|l| l.net_pnl_usd()).sum();
                let xyz_pnl: f64 = ledgers.values().filter(|l| l.track == TrackKind::XyzSpike).map(|l| l.net_pnl_usd()).sum();
                let arcus_pnl: f64 = ledgers.values().filter(|l| l.track == TrackKind::ArcusSpike).map(|l| l.net_pnl_usd()).sum();
                let bulk_pnl: f64 = ledgers.values().filter(|l| l.track == TrackKind::BulkMaker).map(|l| l.net_pnl_usd()).sum();
                let _ = append_jsonl(
                    &equity_path,
                    &EquityLogRecord {
                        ts_ms: now,
                        mode: mode_str,
                        equity_usd: cur_equity,
                        net_pnl_usd: total_net,
                        exec_net_pnl_usd: total_exec_net,
                        daily_pnl_usd: daily_pnl,
                        volume_usd: total_vol,
                        fills: total_fills,
                        completed_cycles: total_cycles,
                        gross_notional_usd: total_gross,
                        max_dd_usd: max_drawdown_usd,
                        io_pnl_usd: io_pnl,
                        io_grid_pnl_usd: io_grid_pnl,
                        alt_pnl_usd: alt_pnl,
                        xyz_pnl_usd: xyz_pnl,
                        arcus_pnl_usd: arcus_pnl,
                        bulk_pnl_usd: bulk_pnl,
                    },
                );
            }
            _ = status_iv.tick() => {
                let now = now_ms();
                let session_net: f64 = ledgers.values().map(|l| l.net_pnl_usd()).sum();
                let daily_pnl = (equity_cash_base + session_net) - day_start_equity;
                let snap = build_snapshot(now, &ledgers, &quota, daily_pnl, max_drawdown_usd, daily_halted, &halt_reason);
                info!(
                    "[hl-mm {}] net=${:+.3} (exec=${:+.3} cyc=${:+.3} exBest=${:+.3}) | fills={} (q={}/thr={}/race={} aloRej={}) cyc={}(W:{:.0}% <=15s:{}) | openM15={:+.2}bp | p50={:.1}s | req/$v={:.2}",
                    mode_str.to_uppercase(),
                    snap.total_net_pnl_usd,
                    snap.total_exec_net_pnl_usd,
                    snap.completed_cycles_net_pnl_usd,
                    snap.net_pnl_ex_best_cycle_usd,
                    snap.total_fills,
                    snap.total_queue_fills,
                    snap.total_trade_through_fills,
                    snap.total_cancel_race_fills,
                    snap.total_alo_rejections,
                    snap.total_completed_cycles,
                    snap.cycle_win_rate_pct,
                    snap.fast_15s_cycles,
                    snap.open_markout_15s_bps,
                    snap.hold_p50_sec,
                    snap.quota.session_reqs_per_dollar_vol,
                );
            }
        }
    }

    let _ = shutdown_tx.send(true);
    if is_live {
        let now = now_ms();
        for (&v, syms) in &managed_syms_by_venue {
            if let Some(adp) = adapter_for_venue(v, &io_adapter, &hl_main_adapter, &xyz_adapter) {
                let _ = emergency_cancel_managed_on_venue(v, adp, syms, &mut live_orders, now).await;
            }
        }
    }
    let now = now_ms();
    let total_net: f64 = ledgers.values().map(|l| l.net_pnl_usd()).sum();
    let snap = build_snapshot(now, &ledgers, &quota, (equity_cash_base + total_net) - day_start_equity, max_drawdown_usd, daily_halted, &halt_reason);
    let _ = write_json_atomic(&state_path, &snap);
    info!("[hl-mm] v2.3 clean shutdown complete");
    Ok(())
}
