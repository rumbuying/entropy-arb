use crate::alerts::Alerter;
use crate::oms::GridOms;
use anyhow::{anyhow, Result};
use grid_core::{
    apply_fill_lifo, build_ladder, check_trend_pause, compute_desired_orders_at_pivot,
    compute_regime_metrics, evaluate_overlay_step, evaluate_portfolio_risk,
    evaluate_trailing_shift, floor_to_step, is_non_grid_close_fill, lots_unrealized_pnl,
    nearest_level_index, now_ms, preview_grid, quantize_hl_price, recommend_grid_params,
    reconcile_orders, resolve_sticky_pivot, round_to_step, round_to_tick, run_historical_backtest_with_overlay,
    score_scanner_candidate, AccountSnapshot, BacktestRequest, BacktestResult, Candle, DriftPolicy,
    ExchangeOrder, FillEvent, FundingEvent, GridConfig, GridDirection, GridPreview,
    GridRecommendation, GridRecord, GridStatus, InstrumentSpec, LotEntry, MarketBbo,
    MarketSnapshotMeta, NativeStopAction, OrderPolicy, OutOfRangeMode, OverlayConfig,
    OverlayEvalInput, OverlayMode, OverlayPhase, OverlayRuntimeState, PortfolioRiskSummary,
    PositionSnapshot, RegimeMetrics, ScannerCandidate, Side, StopMode, VenueId,
    ACCOUNTING_VERSION_LIFO_V2,
};
use grid_store::{EquityRow, EventRow, GridStore};
use grid_venues::{
    GridVenue, PlaceLimitReq, PlaceNativeStopReq, SharedBbos, SharedSpecs, VenueEvent,
};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineLimits {
    /// If false, runs in Dry-Run mode: real market data & account reads, ZERO live order mutations!
    pub live_trading: bool,
    pub max_grid_margin_usd: f64,
    pub max_total_margin_usd: f64,
    pub reconcile_interval_secs: u64,
    pub accounting_interval_secs: u64,
    pub degraded_alert_after_secs: u64,
    /// #1 Portfolio Total Wallet Exposure cap (max same-side notional / equity)
    pub max_venue_twe: f64,
    /// #1 Portfolio free margin safety floor ratio (free_margin / equity)
    pub min_venue_free_margin_ratio: f64,
}

impl Default for EngineLimits {
    fn default() -> Self {
        Self {
            live_trading: false,
            max_grid_margin_usd: 10_000.0,
            max_total_margin_usd: 50_000.0,
            reconcile_interval_secs: 15,
            accounting_interval_secs: 300,
            degraded_alert_after_secs: 300,
            max_venue_twe: 4.0,
            min_venue_free_margin_ratio: 0.20,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateGridRequest {
    pub config: GridConfig,
    #[serde(default = "default_true")]
    pub auto_start: bool,
}

fn default_true() -> bool {
    true
}

fn deserialize_some<'de, T, D>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AdjustGridRequest {
    pub lower_price: Option<f64>,
    pub upper_price: Option<f64>,
    pub total_margin_usd: Option<f64>,
    pub stop_mode: Option<StopMode>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub stop_lower_price: Option<Option<f64>>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub stop_upper_price: Option<Option<f64>>,
    pub out_of_range: Option<OutOfRangeMode>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub trailing_step_limit: Option<Option<u32>>,
    pub drift_policy: Option<DriftPolicy>,
    pub min_free_margin_usd: Option<f64>,
    pub min_liq_distance_pct: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub max_adverse_funding_apr: Option<Option<f64>>,
    pub unstuck_enabled: Option<bool>,
    pub unstuck_budget_pct: Option<f64>,
    pub trend_pause_enabled: Option<bool>,
    pub adx_pause_threshold: Option<f64>,
    pub flash_drop_pause_pct: Option<f64>,
    pub inventory_skew_enabled: Option<bool>,
    pub inventory_skew_factor: Option<f64>,
    #[serde(default, deserialize_with = "deserialize_some")]
    pub trailing_tp_pct: Option<Option<f64>>,
    #[serde(default)]
    pub overlay: Option<OverlayConfig>,
}

#[derive(Debug, Clone, Serialize)]
pub struct GridDetailView {
    pub record: GridRecord,
    pub levels: Vec<f64>,
    pub bbo: MarketBbo,
    pub position: Option<PositionSnapshot>,
    pub open_orders: Vec<ExchangeOrder>,
    pub suppressed_levels: usize,
    pub last_reconcile_ts: i64,
    pub accounting_delayed: bool,
    pub net_pnl_usd: f64,
    pub unrealized_pnl_usd: f64,
    pub live_funding_apr_pct: Option<f64>,
    pub regime: Option<RegimeMetrics>,
    pub overlay_shadow_net_pnl_usd: f64,
    pub overlay_live_net_pnl_usd: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct VenueStatusView {
    pub venue: VenueId,
    pub has_credentials: bool,
    pub stream_healthy: bool,
    pub supports_native_stop: bool,
    pub markets_loaded: usize,
    pub account: Option<AccountSnapshot>,
    pub accounting_delayed: bool,
    pub portfolio_risk: Option<PortfolioRiskSummary>,
}

struct GridRuntimeState {
    record: GridRecord,
    levels: Vec<f64>,
    open_orders: Vec<ExchangeOrder>,
    last_known_pos: f64,
    last_reconcile_ts: i64,
    suppressed_levels: usize,
    anchor_level: Option<usize>,
    degraded_since: Option<Instant>,
    soft_stop_breach_since: Option<Instant>,
    out_of_range_breach_since: Option<Instant>,
    last_unstuck_at: Option<Instant>,
    trailing_tp_peak: Option<f64>,
}

pub struct GridEngine {
    pub limits: EngineLimits,
    venues: HashMap<VenueId, Arc<dyn GridVenue>>,
    specs: SharedSpecs,
    bbos: SharedBbos,
    store: Arc<GridStore>,
    alerter: Arc<Alerter>,
    oms: GridOms,
    grids: RwLock<HashMap<String, GridRuntimeState>>,
    accounts: RwLock<HashMap<VenueId, AccountSnapshot>>,
    accounting_delayed: RwLock<HashMap<VenueId, bool>>,
    tickers: RwLock<HashMap<(VenueId, String), MarketSnapshotMeta>>,
    regimes: RwLock<HashMap<(VenueId, String), RegimeMetrics>>,
    scanner: RwLock<Vec<ScannerCandidate>>,
    scanner_updated_ts: RwLock<i64>,
    arb_carry_state_path: RwLock<String>,
    arb_config_path: RwLock<String>,
    started_ts: i64,
}

/// Explicit result of attempting to flatten a grid's live overlay leg.
#[derive(Debug, Clone)]
struct OverlayFlattenOutcome {
    confirmed_flat: bool,
    last_known_qty: Option<f64>,
    error: Option<String>,
}

impl GridEngine {
    pub fn new(
        limits: EngineLimits,
        venues: HashMap<VenueId, Arc<dyn GridVenue>>,
        specs: SharedSpecs,
        bbos: SharedBbos,
        store: Arc<GridStore>,
        alerter: Arc<Alerter>,
    ) -> Arc<Self> {
        let arb_state_path = std::env::var("ENTROPY_ARB_CARRY_STATE_PATH")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "/root/code/entropy/perp-arb-rs/logs/carry_state.json".into());
        let arb_cfg_path = std::env::var("ENTROPY_ARB_CONFIG_PATH")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "/root/code/entropy/perp-arb-rs/config/strategy.toml".into());
        Arc::new(Self {
            limits,
            venues,
            specs,
            bbos,
            store,
            alerter,
            oms: GridOms::new(),
            grids: RwLock::new(HashMap::new()),
            accounts: RwLock::new(HashMap::new()),
            accounting_delayed: RwLock::new(HashMap::new()),
            tickers: RwLock::new(HashMap::new()),
            regimes: RwLock::new(HashMap::new()),
            scanner: RwLock::new(Vec::new()),
            scanner_updated_ts: RwLock::new(0),
            arb_carry_state_path: RwLock::new(arb_state_path),
            arb_config_path: RwLock::new(arb_cfg_path),
            started_ts: now_ms(),
        })
    }

    #[cfg(test)]
    pub fn set_external_guard_paths(&self, carry_state_path: String, config_path: String) {
        *self.arb_carry_state_path.write() = carry_state_path;
        *self.arb_config_path.write() = config_path;
    }

    pub fn store(&self) -> &Arc<GridStore> {
        &self.store
    }

    pub fn specs(&self) -> &SharedSpecs {
        &self.specs
    }

    pub fn bbos(&self) -> &SharedBbos {
        &self.bbos
    }

    /// Bootstraps all markets & loads persisted grids WITHOUT ever canceling resting orders or closing positions!
    pub async fn init(&self) -> Result<()> {
        for (vid, venue) in &self.venues {
            match venue.load_markets().await {
                Ok(list) => info!("[{vid}] loaded {} active markets", list.len()),
                Err(e) => warn!("[{vid}] initial load_markets failed (will retry): {e}"),
            }
            // Try initial account snapshot even in read-only mode (Bulk/HL/Lighter support public address reads)
            if let Ok(snap) = venue.fetch_account_snapshot().await {
                info!(
                    "[{vid}] account loaded: equity=${:.2} free=${:.2} positions={}",
                    snap.equity_usd,
                    snap.free_margin_usd,
                    snap.positions.len()
                );
                self.accounts.write().insert(*vid, snap);
            }
        }

        // Load saved grids from SQLite WAL — restart-safe hot takeover!
        let saved = self.store.list_grids()?;
        let mut guard = self.grids.write();
        for mut rec in saved {
            let spec = self.get_or_fallback_spec(rec.config.venue, &rec.config.symbol);
            let levels = build_ladder(
                rec.config.lower_price,
                rec.config.upper_price,
                rec.config.grid_count,
                rec.config.spacing,
                &spec,
            )
            .unwrap_or_default();
            let pos_snap = self
                .accounts
                .read()
                .get(&rec.config.venue)
                .and_then(|a| a.positions.get(&rec.config.symbol))
                .cloned();
            let pos = pos_snap.as_ref().map(|p| p.qty).unwrap_or(0.0);
            // Auto-migrate legacy FIFO grids (accounting_version < 2) by replaying ALL persisted
            // fills chronologically under exact LIFO grid-pairing + stop-loss split!
            if rec.accounting_version < ACCOUNTING_VERSION_LIFO_V2 {
                let fills = self.store.list_fills_asc(&rec.config.id).unwrap_or_default();
                if !fills.is_empty() {
                    let net_fills_qty: f64 = fills
                        .iter()
                        .map(|f| if f.side == Side::Buy { f.qty } else { -f.qty })
                        .sum();
                    let mut rebuilt_lots: Vec<LotEntry> = Vec::new();
                    if let Some(ps) = pos_snap.as_ref() {
                        let pre_qty = ps.qty - net_fills_qty;
                        if pre_qty.abs() > spec.min_qty * 0.25 + 1e-6 && ps.entry_price > 0.0 {
                            rebuilt_lots.push(LotEntry {
                                price: ps.entry_price,
                                qty: pre_qty,
                            });
                        }
                    }
                    let mut grid_profit = 0.0f64;
                    let mut non_grid_pnl = 0.0f64;
                    let mut cycles = 0u64;
                    let mut rebuilt_fees = 0.0f64;
                    for f in &fills {
                        rebuilt_fees += f.fee_usd;
                        let (rpnl, closed_qty) = apply_fill_lifo(
                            &mut rebuilt_lots,
                            f.side,
                            f.price,
                            f.qty,
                            rec.config.direction,
                        );
                        if closed_qty > 1e-12 {
                            if is_non_grid_close_fill(
                                f.is_maker,
                                f.qty,
                                rec.effective_qty_per_grid,
                                f.client_order_id.as_deref(),
                            ) {
                                non_grid_pnl += rpnl;
                            } else {
                                grid_profit += rpnl;
                                cycles += 1;
                            }
                        }
                    }
                    rec.open_lots = rebuilt_lots;
                    rec.grid_profit_usd = grid_profit;
                    rec.non_grid_realized_pnl_usd = non_grid_pnl;
                    rec.realized_pnl_usd = grid_profit + non_grid_pnl;
                    rec.completed_cycles = cycles;
                    rec.total_fees_usd = rebuilt_fees;
                    rec.accounting_version = ACCOUNTING_VERSION_LIFO_V2;
                    let _ = self.store.upsert_grid(&rec);
                    info!(
                        "[{}] migrated to LIFO v2 accounting ({} fills): grid_profit=${:+.4} ({} cycles) non_grid=${:+.4} realized=${:+.4} open_lots={}",
                        rec.config.id,
                        fills.len(),
                        rec.grid_profit_usd,
                        rec.completed_cycles,
                        rec.non_grid_realized_pnl_usd,
                        rec.realized_pnl_usd,
                        rec.open_lots.len()
                    );
                } else {
                    if rec.open_lots.is_empty() && pos.abs() > 1e-12 {
                        if let Some(ps) = pos_snap.as_ref() {
                            if ps.entry_price > 0.0 {
                                rec.open_lots.push(LotEntry {
                                    price: ps.entry_price,
                                    qty: pos,
                                });
                            }
                        }
                    }
                    rec.grid_profit_usd = rec.realized_pnl_usd;
                    rec.non_grid_realized_pnl_usd = 0.0;
                    rec.accounting_version = ACCOUNTING_VERSION_LIFO_V2;
                    let _ = self.store.upsert_grid(&rec);
                }
            } else if rec.open_lots.is_empty() && pos.abs() > 1e-12 {
                // Seed open_lots if empty on a pre-existing adopted position so future TP fills compute exact PnL
                if let Some(ps) = pos_snap.as_ref() {
                    if ps.entry_price > 0.0 {
                        rec.open_lots.push(LotEntry {
                            price: ps.entry_price,
                            qty: pos,
                        });
                    }
                }
            }
            let restored_anchor = rec.anchor_level;
            guard.insert(
                rec.config.id.clone(),
                GridRuntimeState {
                    record: rec,
                    levels,
                    open_orders: Vec::new(),
                    last_known_pos: pos,
                    last_reconcile_ts: 0,
                    suppressed_levels: 0,
                    anchor_level: restored_anchor,
                    degraded_since: None,
                    soft_stop_breach_since: None,
                    out_of_range_breach_since: None,
                    last_unstuck_at: None,
                    trailing_tp_peak: None,
                },
            );
        }
        info!(
            "GridEngine initialized: {} grids restored (live_trading={})",
            guard.len(),
            self.limits.live_trading
        );
        Ok(())
    }

    /// Spawns background WS streams, fast-path fill consumer, periodic reconciler, and non-blocking accounting plane.
    pub fn spawn_background(self: &Arc<Self>, shutdown: watch::Receiver<bool>) {
        let (tx, mut rx) = mpsc::channel::<VenueEvent>(2048);

        // Start venue WS streams for active/watched symbols
        for (vid, venue) in &self.venues {
            let syms: Vec<String> = {
                let g = self.grids.read();
                let mut set: HashSet<String> = g
                    .values()
                    .filter(|s| s.record.config.venue == *vid && s.record.status != GridStatus::Stopped)
                    .map(|s| s.record.config.symbol.clone())
                    .collect();
                // Also watch symbols targeted by active Scheme 1 overlays on this venue
                for s in g.values().filter(|s| {
                    s.record.status != GridStatus::Stopped
                        && s.record.config.overlay.mode != OverlayMode::Off
                        && s.record.config.overlay.venue == Some(*vid)
                }) {
                    let sym = self.resolve_overlay_symbol(
                        *vid,
                        &s.record.config.symbol,
                        s.record.config.overlay.symbol.as_deref(),
                    );
                    set.insert(sym);
                }
                // Always watch a few major tickers if idle so UI has live quotes
                if set.is_empty() {
                    match vid {
                        VenueId::Bulk => {
                            set.insert("HYPE-USD".into());
                            set.insert("BTC-USD".into());
                            set.insert("ETH-USD".into());
                        }
                        VenueId::Hyperliquid => {
                            set.insert("ETH".into());
                            set.insert("BTC".into());
                            set.insert("HYPE".into());
                        }
                        VenueId::Lighter | VenueId::LighterRh => {
                            set.insert("ETH".into());
                            set.insert("BTC".into());
                        }
                        VenueId::Arcus => {
                            set.insert("BTC-USD".into());
                            set.insert("ETH-USD".into());
                        }
                        VenueId::Ondo => {
                            set.insert("BTC-USD.P".into());
                            set.insert("ETH-USD.P".into());
                        }
                        VenueId::Sim => {
                            set.insert("HYPE-USD".into());
                        }
                    }
                }
                set.into_iter().collect()
            };
            let v = Arc::clone(venue);
            let tx_c = tx.clone();
            let sd_c = shutdown.clone();
            tokio::spawn(async move {
                v.start_streams(syms, tx_c, sd_c).await;
            });
        }

        // 1. Fast-Path Event Consumer (WS fills & StreamUp/Down)
        {
            let eng = Arc::clone(self);
            let mut sd = shutdown.clone();
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = sd.changed() => {
                            if *sd.borrow() { break; }
                        }
                        ev = rx.recv() => {
                            match ev {
                                Some(VenueEvent::Fill(fill)) => eng.on_fill(fill).await,
                                Some(VenueEvent::StreamUp(vid)) => {
                                    info!("[{vid}] stream up -> triggering fast convergence");
                                    eng.reconcile_venue(vid).await;
                                }
                                Some(VenueEvent::StreamDown { venue, reason }) => {
                                    eng.on_stream_down(venue, &reason);
                                }
                                Some(VenueEvent::BboUpdated { .. }) | Some(VenueEvent::OrderClosed { .. }) => {}
                                None => break,
                            }
                        }
                    }
                }
            });
        }

        // 2. Periodic Convergence Reconciler (every N secs, default 15s)
        {
            let eng = Arc::clone(self);
            let mut sd = shutdown.clone();
            let interval_s = self.limits.reconcile_interval_secs.max(3);
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(interval_s));
                loop {
                    tokio::select! {
                        _ = sd.changed() => {
                            if *sd.borrow() { break; }
                        }
                        _ = tick.tick() => {
                            eng.reconcile_all().await;
                        }
                    }
                }
            });
        }

        // 3. Async Best-Effort Accounting Plane (funding & equity snapshots; NEVER blocks execution!)
        {
            let eng = Arc::clone(self);
            let mut sd = shutdown.clone();
            let interval_s = self.limits.accounting_interval_secs.max(30);
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(interval_s));
                loop {
                    tokio::select! {
                        _ = sd.changed() => {
                            if *sd.borrow() { break; }
                        }
                        _ = tick.tick() => {
                            eng.run_accounting_sync().await;
                        }
                    }
                }
            });
        }

        // 4. Async Market Intel, Regime Indicators & Grid Opportunity Scanner (every 180s)
        {
            let eng = Arc::clone(self);
            let mut sd = shutdown;
            tokio::spawn(async move {
                // Short delay so initial WS streams & reconciles finish first
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    _ = sd.changed() => {
                        if *sd.borrow() { return; }
                    }
                }
                eng.refresh_market_intel().await;
                let mut tick = tokio::time::interval(Duration::from_secs(180));
                tick.tick().await;
                loop {
                    tokio::select! {
                        _ = sd.changed() => {
                            if *sd.borrow() { break; }
                        }
                        _ = tick.tick() => {
                            eng.refresh_market_intel().await;
                        }
                    }
                }
            });
        }
    }

    fn get_or_fallback_spec(&self, venue: VenueId, symbol: &str) -> InstrumentSpec {
        if let Some(s) = self.specs.read().get(&(venue, symbol.to_string())) {
            return s.clone();
        }
        InstrumentSpec {
            venue,
            symbol: symbol.to_string(),
            base_asset: symbol.to_string(),
            quote_asset: "USDC".into(),
            tick_size: 0.01,
            qty_step: 1e-4,
            price_decimals: 2,
            size_decimals: 4,
            min_qty: 1e-4,
            min_notional: 10.0,
            max_leverage: 20,
            maker_fee_bps: 0.0,
            taker_fee_bps: 3.0,
            market_id: 0,
        }
    }

    // =========================================================================
    // Public API / Operator Actions
    // =========================================================================

    pub fn system_status(&self) -> serde_json::Value {
        let grids = self.grids.read();
        let mut by_status: HashMap<&'static str, usize> = HashMap::new();
        for g in grids.values() {
            *by_status.entry(g.record.status.as_str()).or_insert(0) += 1;
        }
        let venues: Vec<VenueStatusView> = self
            .venues
            .iter()
            .map(|(vid, v)| {
                let mcnt = self
                    .specs
                    .read()
                    .keys()
                    .filter(|(v2, _)| v2 == vid)
                    .count();
                let acct_opt = self.accounts.read().get(vid).cloned();
                let venue_grids: Vec<&GridRecord> = grids
                    .values()
                    .filter(|s| s.record.config.venue == *vid && s.record.status != GridStatus::Stopped)
                    .map(|s| &s.record)
                    .collect();
                let portfolio_risk = acct_opt.as_ref().map(|a| {
                    evaluate_portfolio_risk(
                        a,
                        &venue_grids,
                        self.limits.max_venue_twe,
                        self.limits.min_venue_free_margin_ratio,
                    )
                });
                VenueStatusView {
                    venue: *vid,
                    has_credentials: v.has_credentials(),
                    stream_healthy: v.is_stream_healthy(),
                    supports_native_stop: v.supports_native_stop(),
                    markets_loaded: mcnt,
                    account: acct_opt,
                    accounting_delayed: *self.accounting_delayed.read().get(vid).unwrap_or(&false),
                    portfolio_risk,
                }
            })
            .collect();
        json!({
            "live_trading": self.limits.live_trading,
            "started_ts": self.started_ts,
            "uptime_secs": ((now_ms() - self.started_ts) / 1000).max(0),
            "limits": self.limits,
            "alerting_enabled": self.alerter.is_enabled(),
            "grid_counts": by_status,
            "total_grids": grids.len(),
            "venues": venues,
        })
    }

    pub fn list_markets(&self, venue: Option<VenueId>) -> Vec<InstrumentSpec> {
        let specs = self.specs.read();
        let mut out: Vec<InstrumentSpec> = specs
            .values()
            .filter(|s| venue.map(|v| s.venue == v).unwrap_or(true))
            .cloned()
            .collect();
        out.sort_by(|a, b| a.symbol.cmp(&b.symbol));
        out
    }

    pub async fn preview(&self, cfg: &GridConfig) -> Result<GridPreview> {
        let venue = self
            .venues
            .get(&cfg.venue)
            .ok_or_else(|| anyhow!("venue {} is not enabled", cfg.venue))?;
        if !self.specs.read().contains_key(&(cfg.venue, cfg.symbol.clone())) {
            let _ = venue.load_markets().await;
        }
        let spec = self
            .specs
            .read()
            .get(&(cfg.venue, cfg.symbol.clone()))
            .cloned()
            .ok_or_else(|| anyhow!("market {} not found on {}", cfg.symbol, cfg.venue))?;
        let bbo = venue
            .fetch_bbo(&cfg.symbol)
            .await
            .unwrap_or_else(|_| {
                self.bbos
                    .read()
                    .get(&(cfg.venue, cfg.symbol.clone()))
                    .copied()
                    .unwrap_or_default()
            });
        let existing_pos = if cfg.adopt_existing_position {
            if let Ok(snap) = venue.fetch_account_snapshot().await {
                self.accounts.write().insert(cfg.venue, snap.clone());
                snap.positions
                    .get(&cfg.symbol)
                    .map(|p| p.qty)
                    .unwrap_or(0.0)
            } else {
                0.0
            }
        } else {
            0.0
        };
        let mut preview = preview_grid(cfg, &spec, bbo.reference_price(), existing_pos);
        // Enrich preview with live funding APR & portfolio TWE impact!
        if let Some(meta) = self.tickers.read().get(&(cfg.venue, cfg.symbol.clone())) {
            let f_apr = meta.funding_apr_pct;
            preview.live_funding_apr_pct = Some(f_apr);
            // Est daily funding at 50% average grid fill
            let avg_ntl = preview.max_notional_usd * 0.5;
            let est_daily = match cfg.direction {
                GridDirection::Long => -avg_ntl * (f_apr / 100.0) / 365.0,
                GridDirection::Short => avg_ntl * (f_apr / 100.0) / 365.0,
                GridDirection::Neutral => 0.0,
            };
            preview.est_daily_funding_usd = Some(est_daily);
            let adverse_f = match cfg.direction {
                GridDirection::Long => f_apr,
                GridDirection::Short => -f_apr,
                GridDirection::Neutral => f_apr.abs(),
            };
            if adverse_f > 25.0 {
                preview.warnings.push(format!(
                    "实时逆向资金费偏高 ({:+.1}% APR，半仓预计日费 {:+.2} USD)",
                    f_apr, est_daily
                ));
            }
        }
        if let Some(acct) = self.accounts.read().get(&cfg.venue).cloned() {
            if acct.equity_usd > 1.0 {
                let cur_ntl: f64 = acct
                    .positions
                    .values()
                    .map(|p| p.qty.abs() * if p.mark_price > 0.0 { p.mark_price } else { p.entry_price })
                    .sum();
                let twe_after = (cur_ntl + preview.max_notional_usd) / acct.equity_usd;
                preview.portfolio_twe_after = Some(twe_after);
                if twe_after > self.limits.max_venue_twe {
                    preview.warnings.push(format!(
                        "该所满仓组合总敞口 TWE 将达 {:.2}x（超过组合安全上限 {:.1}x）",
                        twe_after, self.limits.max_venue_twe
                    ));
                }
            }
        }
        Ok(preview)
    }

    pub async fn create_grid(&self, mut req: CreateGridRequest) -> Result<GridRecord> {
        if req.config.id.trim().is_empty() {
            let short = &uuid::Uuid::new_v4().simple().to_string()[..8];
            req.config.id = format!("g-{short}");
        }
        if req.config.total_margin_usd > self.limits.max_grid_margin_usd {
            return Err(anyhow!(
                "total_margin_usd ({}) exceeds engine cap ({})",
                req.config.total_margin_usd,
                self.limits.max_grid_margin_usd
            ));
        }
        let active_margin: f64 = self
            .grids
            .read()
            .values()
            .filter(|g| g.record.status != GridStatus::Stopped)
            .map(|g| g.record.config.total_margin_usd)
            .sum();
        if active_margin + req.config.total_margin_usd > self.limits.max_total_margin_usd {
            return Err(anyhow!(
                "total active margin ({:.2}) would exceed cap ({:.2})",
                active_margin + req.config.total_margin_usd,
                self.limits.max_total_margin_usd
            ));
        }

        self.validate_overlay_config(Some(&req.config.id), &req.config, false)
            .await?;
        let prev = self.preview(&req.config).await?;
        if !prev.valid {
            return Err(anyhow!("invalid grid config: {}", prev.errors.join("; ")));
        }
        let now = now_ms();
        let initial_status = if req.auto_start {
            GridStatus::Running
        } else {
            GridStatus::Paused
        };
        let adopted_pos = self
            .accounts
            .read()
            .get(&req.config.venue)
            .and_then(|a| a.positions.get(&req.config.symbol))
            .cloned();
        let existing_pos = adopted_pos.as_ref().map(|p| p.qty).unwrap_or(0.0);
        let initial_lots = if req.config.adopt_existing_position && existing_pos.abs() > 1e-12 {
            let entry_px = adopted_pos
                .as_ref()
                .map(|p| if p.entry_price > 0.0 { p.entry_price } else { prev.reference_price })
                .unwrap_or(prev.reference_price);
            vec![LotEntry {
                price: entry_px,
                qty: existing_pos,
            }]
        } else {
            Vec::new()
        };
        let rec = GridRecord {
            config: req.config.clone(),
            status: initial_status,
            status_reason: None,
            effective_qty_per_grid: prev.qty_per_grid,
            trailing_shifts_done: 0,
            realized_pnl_usd: 0.0,
            grid_profit_usd: 0.0,
            non_grid_realized_pnl_usd: 0.0,
            total_fees_usd: 0.0,
            total_funding_usd: 0.0,
            completed_cycles: 0,
            anchor_level: None,
            open_lots: initial_lots,
            accounting_version: ACCOUNTING_VERSION_LIFO_V2,
            unstuck_realized_loss_usd: 0.0,
            overlay_state: OverlayRuntimeState::default(),
            created_ts: now,
            updated_ts: now,
        };
        self.store.upsert_grid(&rec)?;
        self.store.log_event(
            Some(&rec.config.id),
            "info",
            "grid_created",
            &format!(
                "Created {} {} grid [{}, {}] x{} qty={} (adopt={})",
                rec.config.venue,
                rec.config.symbol,
                rec.config.lower_price,
                rec.config.upper_price,
                rec.config.grid_count,
                rec.effective_qty_per_grid,
                rec.config.adopt_existing_position
            ),
            None,
        );

        let existing_pos = self
            .accounts
            .read()
            .get(&rec.config.venue)
            .and_then(|a| a.positions.get(&rec.config.symbol))
            .map(|p| p.qty)
            .unwrap_or(0.0);

        self.grids.write().insert(
            rec.config.id.clone(),
            GridRuntimeState {
                record: rec.clone(),
                levels: prev.levels,
                open_orders: Vec::new(),
                last_known_pos: existing_pos,
                last_reconcile_ts: 0,
                suppressed_levels: 0,
                anchor_level: None,
                degraded_since: None,
                soft_stop_breach_since: None,
                out_of_range_breach_since: None,
                last_unstuck_at: None,
                trailing_tp_peak: None,
            },
        );

        // Best-effort set leverage on exchange when live
        if self.limits.live_trading {
            if let Some(v) = self.venues.get(&rec.config.venue) {
                let _ = v.set_leverage(&rec.config.symbol, rec.config.leverage).await;
            }
        }

        if req.auto_start {
            self.reconcile_grid(&rec.config.id).await;
        }
        Ok(self
            .grids
            .read()
            .get(&rec.config.id)
            .map(|s| s.record.clone())
            .unwrap_or(rec))
    }

    pub async fn start_or_resume_grid(&self, grid_id: &str) -> Result<GridRecord> {
        let rec = {
            let mut guard = self.grids.write();
            let st = guard
                .get_mut(grid_id)
                .ok_or_else(|| anyhow!("grid not found: {grid_id}"))?;
            if st.record.status == GridStatus::Stopped {
                return Err(anyhow!("cannot resume a STOPPED grid; create a new grid"));
            }
            st.record.status = GridStatus::Running;
            st.record.status_reason = None;
            st.record.updated_ts = now_ms();
            st.degraded_since = None;
            st.soft_stop_breach_since = None;
            st.record.clone()
        };
        self.store.upsert_grid(&rec)?;
        self.store.log_event(
            Some(grid_id),
            "info",
            "grid_resumed",
            "Grid resumed by operator",
            None,
        );
        self.reconcile_grid(grid_id).await;
        Ok(self
            .grids
            .read()
            .get(grid_id)
            .map(|s| s.record.clone())
            .unwrap_or(rec))
    }

    pub async fn pause_grid(&self, grid_id: &str) -> Result<GridRecord> {
        let (venue_id, symbol, orders_to_cancel, rec) = {
            let mut guard = self.grids.write();
            let st = guard
                .get_mut(grid_id)
                .ok_or_else(|| anyhow!("grid not found: {grid_id}"))?;
            st.record.status = GridStatus::Paused;
            st.record.status_reason = Some("paused_by_user".into());
            st.record.updated_ts = now_ms();
            (
                st.record.config.venue,
                st.record.config.symbol.clone(),
                st.open_orders.clone(),
                st.record.clone(),
            )
        };
        self.store.upsert_grid(&rec)?;
        // Cancel open grid limit orders (keep native stop if any!)
        if self.limits.live_trading {
            if let Some(venue) = self.venues.get(&venue_id) {
                for o in orders_to_cancel.into_iter().filter(|o| !o.is_stop) {
                    let _ = venue
                        .cancel_order(&symbol, &o.order_id, o.client_order_id.as_deref())
                        .await;
                }
            }
        }
        self.store.log_event(
            Some(grid_id),
            "info",
            "grid_paused",
            "Grid paused (resting limit orders canceled, position preserved)",
            None,
        );
        Ok(rec)
    }

    pub async fn adjust_grid(&self, grid_id: &str, patch: AdjustGridRequest) -> Result<GridRecord> {
        let (prev_cfg, prev_ov_state) = {
            let guard = self.grids.read();
            let st = guard
                .get(grid_id)
                .ok_or_else(|| anyhow!("grid not found: {grid_id}"))?;
            if st.record.status == GridStatus::Stopped {
                return Err(anyhow!("cannot adjust STOPPED grid"));
            }
            (st.record.config.clone(), st.record.overlay_state.clone())
        };
        let mut next_cfg = prev_cfg.clone();
        if let Some(lp) = patch.lower_price {
            next_cfg.lower_price = lp;
        }
        if let Some(up) = patch.upper_price {
            next_cfg.upper_price = up;
        }
        if let Some(m) = patch.total_margin_usd {
            next_cfg.total_margin_usd = m;
        }
        if let Some(sm) = patch.stop_mode {
            next_cfg.stop_mode = sm;
            if sm == StopMode::None {
                next_cfg.stop_lower_price = None;
                next_cfg.stop_upper_price = None;
            }
        }
        if let Some(sl) = patch.stop_lower_price {
            if next_cfg.stop_mode != StopMode::None || sl.is_none() {
                next_cfg.stop_lower_price = sl;
            }
        }
        if let Some(su) = patch.stop_upper_price {
            if next_cfg.stop_mode != StopMode::None || su.is_none() {
                next_cfg.stop_upper_price = su;
            }
        }
        if let Some(oor) = patch.out_of_range {
            next_cfg.out_of_range = oor;
        }
        if let Some(tl) = patch.trailing_step_limit {
            next_cfg.trailing_step_limit = tl;
        }
        if let Some(dp) = patch.drift_policy {
            next_cfg.drift_policy = dp;
        }
        if let Some(fm) = patch.min_free_margin_usd {
            next_cfg.min_free_margin_usd = fm;
        }
        if let Some(ld) = patch.min_liq_distance_pct {
            next_cfg.min_liq_distance_pct = ld;
        }
        if let Some(mf) = patch.max_adverse_funding_apr {
            next_cfg.max_adverse_funding_apr = mf;
        }
        if let Some(ue) = patch.unstuck_enabled {
            next_cfg.unstuck_enabled = ue;
        }
        if let Some(ub) = patch.unstuck_budget_pct {
            next_cfg.unstuck_budget_pct = ub.clamp(5.0, 100.0);
        }
        if let Some(tp) = patch.trend_pause_enabled {
            next_cfg.trend_pause_enabled = tp;
        }
        if let Some(adx) = patch.adx_pause_threshold {
            next_cfg.adx_pause_threshold = adx.clamp(15.0, 60.0);
        }
        if let Some(fd) = patch.flash_drop_pause_pct {
            next_cfg.flash_drop_pause_pct = fd.clamp(0.5, 20.0);
        }
        if let Some(sk) = patch.inventory_skew_enabled {
            next_cfg.inventory_skew_enabled = sk;
        }
        if let Some(sf) = patch.inventory_skew_factor {
            next_cfg.inventory_skew_factor = sf.clamp(0.0, 0.8);
        }
        if let Some(ttp) = patch.trailing_tp_pct {
            next_cfg.trailing_tp_pct = ttp;
        }
        if let Some(ov) = patch.overlay {
            next_cfg.overlay = ov;
        }

        let prev_live_owned = prev_cfg.overlay.mode == OverlayMode::Live
            && (prev_ov_state.live_adopted || prev_ov_state.live_qty.abs() > 1e-12);
        let same_live_target = next_cfg.overlay.mode == OverlayMode::Live
            && prev_cfg.overlay.venue == next_cfg.overlay.venue
            && prev_cfg.overlay.symbol == next_cfg.overlay.symbol;

        self.validate_overlay_config(Some(grid_id), &next_cfg, prev_live_owned && same_live_target)
            .await?;
        let prev = self.preview(&next_cfg).await?;
        if !prev.valid {
            return Err(anyhow!("invalid adjustment: {}", prev.errors.join("; ")));
        }

        // If a previous live overlay leg is STILL pending flatten from an earlier switch/failure,
        // ALWAYS target that authoritative `(pending_flatten_venue, pending_flatten_symbol)` first
        // — NEVER let a second config switch overwrite or erase unconfirmed old-leg ownership!
        let mut old_live_flat_outcome: Option<(VenueId, String, String, OverlayFlattenOutcome)> = None;
        if let (Some(pending_v), Some(pending_sym)) = (
            prev_ov_state.pending_flatten_venue,
            prev_ov_state.pending_flatten_symbol.clone(),
        ) {
            let pending_reason = prev_ov_state
                .pending_flatten_reason
                .clone()
                .unwrap_or_else(|| "overlay_mode_or_venue_changed".into());
            let outcome = if self.limits.live_trading {
                self.flatten_overlay_leg(grid_id, pending_v, &pending_sym, &pending_reason)
                    .await
            } else {
                OverlayFlattenOutcome {
                    confirmed_flat: true,
                    last_known_qty: Some(0.0),
                    error: None,
                }
            };
            old_live_flat_outcome = Some((pending_v, pending_sym, pending_reason, outcome));
        } else if prev_live_owned && !same_live_target {
            if let Some(old_ov_venue) = prev_cfg.overlay.venue {
                let old_ov_sym = prev_ov_state.resolved_symbol.clone().unwrap_or_else(|| {
                    self.resolve_overlay_symbol(
                        old_ov_venue,
                        &prev_cfg.symbol,
                        prev_cfg.overlay.symbol.as_deref(),
                    )
                });
                let reason_s = "overlay_mode_or_venue_changed".to_string();
                let outcome = if self.limits.live_trading {
                    self.flatten_overlay_leg(grid_id, old_ov_venue, &old_ov_sym, &reason_s)
                        .await
                } else {
                    OverlayFlattenOutcome {
                        confirmed_flat: true,
                        last_known_qty: Some(0.0),
                        error: None,
                    }
                };
                old_live_flat_outcome = Some((old_ov_venue, old_ov_sym, reason_s, outcome));
            }
        }

        let mut unconfirmed_alert: Option<(VenueId, String, f64, String)> = None;
        let rec = {
            let mut guard = self.grids.write();
            let st = guard
                .get_mut(grid_id)
                .ok_or_else(|| anyhow!("grid not found: {grid_id}"))?;
            st.record.config = next_cfg;
            if let Some((old_v, old_sym, old_reason, outcome)) = old_live_flat_outcome {
                if outcome.confirmed_flat {
                    st.record.overlay_state.live_qty = 0.0;
                    st.record.overlay_state.live_avg_entry = 0.0;
                    st.record.overlay_state.live_notional_usd = 0.0;
                    st.record.overlay_state.live_unrealized_pnl_usd = 0.0;
                    st.record.overlay_state.live_liq_price = None;
                    st.record.overlay_state.live_adopted = false;
                    st.record.overlay_state.pending_flatten_venue = None;
                    st.record.overlay_state.pending_flatten_symbol = None;
                    st.record.overlay_state.pending_flatten_reason = None;
                    st.record.overlay_state.last_exec_error = None;
                } else {
                    // Retain old venue/symbol & ownership, pause new leg, and alert!
                    if let Some(rem) = outcome.last_known_qty {
                        st.record.overlay_state.live_qty = rem;
                    }
                    st.record.overlay_state.live_adopted = true;
                    st.record.overlay_state.resolved_symbol = Some(old_sym.clone());
                    st.record.overlay_state.pending_flatten_venue = Some(old_v);
                    st.record.overlay_state.pending_flatten_symbol = Some(old_sym.clone());
                    st.record.overlay_state.pending_flatten_reason = Some(old_reason);
                    let err_msg = outcome
                        .error
                        .unwrap_or_else(|| "overlay_flatten_unconfirmed".into());
                    st.record.overlay_state.last_exec_error = Some(err_msg.clone());
                    st.record.overlay_state.last_reason = format!(
                        "旧机动腿 ({old_v} {old_sym}) 平仓未确认，已保留持仓归属并暂停新腿: {err_msg}"
                    );
                    unconfirmed_alert = Some((old_v, old_sym, st.record.overlay_state.live_qty, err_msg));
                }
            }
            if st.record.config.overlay.mode == OverlayMode::Off
                && !st.record.overlay_state.has_pending_flatten()
            {
                st.record.overlay_state.phase = OverlayPhase::Off;
                st.record.overlay_state.target_notional_usd = 0.0;
                st.record.overlay_state.conflict_reason = None;
                st.record.overlay_state.suggest_pause_grid_entries = false;
                st.record.overlay_state.last_exec_error = None;
                st.record.overlay_state.last_reason = "机动合约腿已关闭".into();
            }
            st.record.effective_qty_per_grid = prev.qty_per_grid;
            st.record.updated_ts = now_ms();
            st.levels = prev.levels;
            st.anchor_level = None;
            st.record.anchor_level = None;
            st.record.clone()
        };
        self.store.upsert_grid(&rec)?;
        if let Some((old_v, old_sym, rem_qty, err_msg)) = unconfirmed_alert {
            let msg = format!(
                "切换配置时旧实盘机动腿 {old_v} {old_sym} 平仓未确认 (保留残仓={rem_qty:+.6}): {err_msg}；已暂停新机动腿等待自动重试平仓"
            );
            self.store
                .log_event(Some(grid_id), "error", "overlay_flatten_unconfirmed", &msg, None);
            self.alerter.notify(
                &format!("overlay_flatten_fail:{grid_id}"),
                "error",
                &format!("机动合约旧腿平仓未确认 · {grid_id}"),
                &msg,
            );
        }
        self.store.log_event(
            Some(grid_id),
            "info",
            "grid_adjusted",
            &format!(
                "Adjusted range=[{}, {}] margin={} stop={:?}",
                rec.config.lower_price,
                rec.config.upper_price,
                rec.config.total_margin_usd,
                rec.config.stop_mode
            ),
            None,
        );
        if rec.status.is_active() {
            self.reconcile_grid(grid_id).await;
        }
        Ok(rec)
    }

    pub async fn stop_grid(&self, grid_id: &str, flatten: bool, reason: &str) -> Result<GridRecord> {
        let (venue_id, symbol, ov_cfg, ov_state, mut rec) = {
            let mut guard = self.grids.write();
            let st = guard
                .get_mut(grid_id)
                .ok_or_else(|| anyhow!("grid not found: {grid_id}"))?;
            st.record.status = GridStatus::Stopped;
            st.record.status_reason = Some(reason.to_string());
            st.record.overlay_state.suggest_pause_grid_entries = false;
            st.record.updated_ts = now_ms();
            (
                st.record.config.venue,
                st.record.config.symbol.clone(),
                st.record.config.overlay.clone(),
                st.record.overlay_state.clone(),
                st.record.clone(),
            )
        };
        self.store.upsert_grid(&rec)?;

        if self.limits.live_trading {
            if let Some(venue) = self.venues.get(&venue_id) {
                let _ = venue.cancel_all(Some(&symbol)).await;
                if flatten {
                    self.flatten_symbol_cleanly(venue, &symbol, grid_id).await;
                }
            }
            // Linked Scheme 1 Live overlay cleanup on grid stop (also handles any previously pending old leg)!
            let target_ov: Option<(VenueId, String)> = if ov_state.has_pending_flatten() {
                ov_state
                    .pending_flatten_venue
                    .zip(ov_state.pending_flatten_symbol.clone())
            } else if ov_cfg.mode == OverlayMode::Live {
                ov_cfg.venue.map(|ov_venue_id| {
                    let ov_sym = ov_state.resolved_symbol.clone().unwrap_or_else(|| {
                        self.resolve_overlay_symbol(ov_venue_id, &symbol, ov_cfg.symbol.as_deref())
                    });
                    (ov_venue_id, ov_sym)
                })
            } else {
                None
            };
            if let Some((ov_venue_id, ov_sym)) = target_ov {
                let has_live_ov = ov_state.has_pending_flatten()
                    || ov_state.live_adopted
                    || ov_state.live_qty.abs() > 1e-12;
                if flatten && has_live_ov {
                    let flat_res = self
                        .flatten_overlay_leg(grid_id, ov_venue_id, &ov_sym, reason)
                        .await;
                    let mut alert_msg: Option<String> = None;
                    if let Some(st) = self.grids.write().get_mut(grid_id) {
                        if flat_res.confirmed_flat {
                            st.record.overlay_state.live_qty = 0.0;
                            st.record.overlay_state.live_avg_entry = 0.0;
                            st.record.overlay_state.live_notional_usd = 0.0;
                            st.record.overlay_state.live_unrealized_pnl_usd = 0.0;
                            st.record.overlay_state.live_liq_price = None;
                            st.record.overlay_state.live_adopted = false;
                            st.record.overlay_state.phase = OverlayPhase::Off;
                            st.record.overlay_state.target_notional_usd = 0.0;
                            st.record.overlay_state.pending_flatten_venue = None;
                            st.record.overlay_state.pending_flatten_symbol = None;
                            st.record.overlay_state.pending_flatten_reason = None;
                            st.record.overlay_state.last_exec_error = None;
                            st.record.overlay_state.last_reason =
                                format!("主网格停机平仓 ({reason})，已同步平掉实盘机动合约腿");
                        } else {
                            // DO NOT clear ownership/position until exchange confirms flat!
                            if let Some(rem) = flat_res.last_known_qty {
                                st.record.overlay_state.live_qty = rem;
                            }
                            st.record.overlay_state.live_adopted = true;
                            st.record.overlay_state.resolved_symbol = Some(ov_sym.clone());
                            st.record.overlay_state.pending_flatten_venue = Some(ov_venue_id);
                            st.record.overlay_state.pending_flatten_symbol = Some(ov_sym.clone());
                            st.record.overlay_state.pending_flatten_reason =
                                Some(reason.to_string());
                            let err_msg = flat_res
                                .error
                                .unwrap_or_else(|| "overlay_flatten_unconfirmed".into());
                            st.record.overlay_state.last_exec_error = Some(err_msg.clone());
                            st.record.overlay_state.last_reason = format!(
                                "主网格停机平仓 ({reason})，实盘机动合约腿 ({ov_venue_id} {ov_sym}) 平仓未确认，保留归属待重试: {err_msg}"
                            );
                            alert_msg = Some(format!(
                                "主网格 {grid_id} 停机平仓时，实盘机动合约腿 {ov_venue_id} {ov_sym} 平仓未确认 (保留残仓={:+.6}): {err_msg}",
                                st.record.overlay_state.live_qty
                            ));
                        }
                        st.record.updated_ts = now_ms();
                        rec = st.record.clone();
                    }
                    let _ = self.store.upsert_grid(&rec);
                    if let Some(msg) = alert_msg {
                        self.store.log_event(
                            Some(grid_id),
                            "error",
                            "overlay_flatten_unconfirmed",
                            &msg,
                            None,
                        );
                        self.alerter.notify(
                            &format!("overlay_flatten_fail:{grid_id}"),
                            "error",
                            &format!("机动合约停机平仓未确认 · {grid_id}"),
                            &msg,
                        );
                    }
                } else if !flatten && has_live_ov {
                    self.store.log_event(
                        Some(grid_id),
                        "warn",
                        "overlay_preserved_on_stop",
                        &format!(
                            "Grid stopped without flatten; live overlay position on {} {} ({:+.6}) preserved",
                            ov_venue_id, ov_sym, ov_state.live_qty
                        ),
                        None,
                    );
                }
            }
        }
        if let Some(st) = self.grids.write().get_mut(grid_id) {
            st.open_orders.clear();
        }
        let _ = self.store.replace_open_orders(grid_id, &[]);
        self.store.log_event(
            Some(grid_id),
            "warn",
            "grid_stopped",
            &format!("Grid stopped (flatten={flatten}, reason={reason})"),
            None,
        );
        self.alerter.notify(
            &format!("stopped:{grid_id}"),
            "warn",
            &format!("Grid {grid_id} STOPPED"),
            &format!("{} {} flatten={} reason={}", venue_id, symbol, flatten, reason),
        );
        Ok(rec)
    }

    pub async fn emergency_cancel_all(&self, venue_id: VenueId) -> Result<()> {
        let venue = self
            .venues
            .get(&venue_id)
            .ok_or_else(|| anyhow!("venue {venue_id} not enabled"))?;
        if self.limits.live_trading {
            venue.cancel_all(None).await?;
        }
        self.store.log_event(
            None,
            "warn",
            "emergency_cancel_all",
            &format!("Emergency cancel_all executed on {venue_id}"),
            None,
        );
        Ok(())
    }

    pub fn list_grid_views(&self) -> Vec<GridDetailView> {
        let guard = self.grids.read();
        let accts = self.accounts.read();
        let bbos = self.bbos.read();
        let delays = self.accounting_delayed.read();
        let mut out: Vec<GridDetailView> = guard
            .values()
            .map(|st| self.build_detail_view(st, &accts, &bbos, &delays))
            .collect();
        out.sort_by(|a, b| b.record.created_ts.cmp(&a.record.created_ts));
        out
    }

    pub fn get_grid_view(&self, grid_id: &str) -> Option<GridDetailView> {
        let guard = self.grids.read();
        let st = guard.get(grid_id)?;
        let accts = self.accounts.read();
        let bbos = self.bbos.read();
        let delays = self.accounting_delayed.read();
        Some(self.build_detail_view(st, &accts, &bbos, &delays))
    }

    fn build_detail_view(
        &self,
        st: &GridRuntimeState,
        accts: &HashMap<VenueId, AccountSnapshot>,
        bbos: &HashMap<(VenueId, String), MarketBbo>,
        delays: &HashMap<VenueId, bool>,
    ) -> GridDetailView {
        let cfg = &st.record.config;
        let bbo = bbos
            .get(&(cfg.venue, cfg.symbol.clone()))
            .copied()
            .unwrap_or_default();
        let pos = accts
            .get(&cfg.venue)
            .and_then(|a| a.positions.get(&cfg.symbol))
            .cloned();
        let mark_px = if bbo.mark > 0.0 {
            bbo.mark
        } else if bbo.bid > 0.0 && bbo.ask > 0.0 {
            0.5 * (bbo.bid + bbo.ask)
        } else {
            pos.as_ref().map(|p| p.mark_price).unwrap_or(0.0)
        };
        let exchange_upnl = pos.as_ref().map(|p| p.unrealized_pnl).unwrap_or(0.0);
        let lots_qty: f64 = st.record.open_lots.iter().map(|l| l.qty).sum();
        let pos_qty = pos.as_ref().map(|p| p.qty).unwrap_or(0.0);
        // Compute unrealized PnL on the exact same open-lot stack as `realized_pnl_usd` whenever
        // `open_lots` aligns with live exchange inventory, eliminating FIFO/LIFO vs exchange-avg-cost drift!
        let upnl = if !st.record.open_lots.is_empty()
            && mark_px > 0.0
            && (lots_qty - pos_qty).abs() <= pos_qty.abs().max(1.0) * 0.05 + 1e-6
        {
            lots_unrealized_pnl(&st.record.open_lots, mark_px)
        } else {
            exchange_upnl
        };
        let net_pnl = st.record.realized_pnl_usd + st.record.total_funding_usd
            - st.record.total_fees_usd
            + upnl;
        let live_funding_apr_pct = self
            .tickers
            .read()
            .get(&(cfg.venue, cfg.symbol.clone()))
            .map(|m| m.funding_apr_pct);
        let regime = self
            .regimes
            .read()
            .get(&(cfg.venue, cfg.symbol.clone()))
            .cloned();
        let overlay_shadow_net_pnl_usd = st.record.overlay_state.shadow_net_pnl_usd();
        let overlay_live_net_pnl_usd = st.record.overlay_state.live_net_pnl_usd();
        GridDetailView {
            record: st.record.clone(),
            levels: st.levels.clone(),
            bbo,
            position: pos,
            open_orders: st.open_orders.clone(),
            suppressed_levels: st.suppressed_levels,
            last_reconcile_ts: st.last_reconcile_ts,
            accounting_delayed: *delays.get(&cfg.venue).unwrap_or(&false),
            net_pnl_usd: net_pnl,
            unrealized_pnl_usd: upnl,
            live_funding_apr_pct,
            regime,
            overlay_shadow_net_pnl_usd,
            overlay_live_net_pnl_usd,
        }
    }

    pub fn list_fills(&self, grid_id: &str, limit: usize) -> Result<Vec<FillEvent>> {
        self.store.list_fills(grid_id, limit)
    }

    pub fn list_funding(&self, grid_id: &str, limit: usize) -> Result<Vec<FundingEvent>> {
        self.store.list_funding(grid_id, limit)
    }

    pub fn list_events(&self, grid_id: Option<&str>, limit: usize) -> Result<Vec<EventRow>> {
        self.store.list_events(grid_id, limit)
    }

    pub fn list_equity(&self, venue: Option<&str>, limit: usize) -> Result<Vec<EquityRow>> {
        self.store.list_equity(venue, limit)
    }

    // =========================================================================
    // Core Execution Plane: Fast-Path Fill & Self-Healing Reconciler
    // =========================================================================

    fn on_stream_down(&self, venue: VenueId, reason: &str) {
        let mut guard = self.grids.write();
        let mut degraded_cnt = 0usize;
        for st in guard.values_mut() {
            if st.record.config.venue == venue && st.record.status == GridStatus::Running {
                st.record.status = GridStatus::Degraded;
                st.record.status_reason = Some(format!("stream_down:{reason}"));
                st.record.updated_ts = now_ms();
                if st.degraded_since.is_none() {
                    st.degraded_since = Some(Instant::now());
                }
                let _ = self.store.upsert_grid(&st.record);
                degraded_cnt += 1;
            }
        }
        // NOTE: NEVER cancel resting orders or close positions on stream down!
        if degraded_cnt > 0 {
            warn!("[{venue}] stream down ({reason}) -> {degraded_cnt} active grid(s) entered DEGRADED (resting orders preserved)");
        } else {
            tracing::debug!("[{venue}] idle stream disconnected ({reason}) (no active grids on venue)");
        }
    }

    /// Fast-path WS fill handler (<50ms refill placement).
    pub async fn on_fill(&self, fill: FillEvent) {
        // Locate owning active grid
        let target = {
            let mut guard = self.grids.write();
            let mut found = None;
            for (gid, st) in guard.iter_mut() {
                if st.record.config.venue != fill.venue || st.record.config.symbol != fill.symbol {
                    continue;
                }
                if !st.record.status.is_active() {
                    continue;
                }
                // Check cloid ownership if venue supports it and multiple grids exist
                let is_new = self.store.insert_fill(gid, &fill).unwrap_or(false);
                if !is_new {
                    return; // Duplicate WS fill
                }
                st.record.total_fees_usd += fill.fee_usd;
                let signed = match fill.side {
                    Side::Buy => fill.qty,
                    Side::Sell => -fill.qty,
                };
                st.last_known_pos += signed;

                // #7 Exact LIFO (adjacent-grid pairing) lot realized PnL accounting + grid vs stop-loss split
                let (lifo_rpnl, closed_qty) = apply_fill_lifo(
                    &mut st.record.open_lots,
                    fill.side,
                    fill.price,
                    fill.qty,
                    st.record.config.direction,
                );
                if closed_qty > 1e-12 {
                    if is_non_grid_close_fill(
                        fill.is_maker,
                        fill.qty,
                        st.record.effective_qty_per_grid,
                        fill.client_order_id.as_deref(),
                    ) {
                        st.record.non_grid_realized_pnl_usd += lifo_rpnl;
                    } else {
                        st.record.grid_profit_usd += lifo_rpnl;
                        st.record.completed_cycles += 1;
                    }
                    st.record.realized_pnl_usd =
                        st.record.grid_profit_usd + st.record.non_grid_realized_pnl_usd;
                } else {
                    // Fallback only if closing an adopted position that had no seeded lots
                    let is_closing = match st.record.config.direction {
                        GridDirection::Long => fill.side == Side::Sell,
                        GridDirection::Short => fill.side == Side::Buy,
                        GridDirection::Neutral => false,
                    };
                    if is_closing && st.levels.len() >= 2 {
                        let avg_step = (st.record.config.upper_price - st.record.config.lower_price)
                            / (st.record.config.grid_count as f64);
                        st.record.grid_profit_usd += avg_step * fill.qty;
                        st.record.realized_pnl_usd =
                            st.record.grid_profit_usd + st.record.non_grid_realized_pnl_usd;
                        st.record.completed_cycles += 1;
                    }
                }
                // Compute adjacent level refill & persist sticky anchor to filled grid line
                let idx = nearest_level_index(&st.levels, fill.price);
                st.anchor_level = Some(idx);
                st.record.anchor_level = Some(idx);
                st.record.updated_ts = now_ms();
                let _ = self.store.upsert_grid(&st.record);
                let next_idx = match fill.side {
                    Side::Buy => (idx + 1 < st.levels.len()).then_some(idx + 1),
                    Side::Sell => (idx > 0).then_some(idx - 1),
                };
                let next_side = fill.side.opposite();
                let reduce_only = match st.record.config.direction {
                    GridDirection::Long => next_side == Side::Sell,
                    GridDirection::Short => next_side == Side::Buy,
                    GridDirection::Neutral => false,
                };
                let allow_refill = st.record.status == GridStatus::Running || reduce_only;
                found = Some((
                    gid.clone(),
                    st.record.config.clone(),
                    st.record.effective_qty_per_grid,
                    next_idx.map(|j| (j, st.levels[j])),
                    next_side,
                    reduce_only,
                    allow_refill,
                ));
                break;
            }
            found
        };

        let Some((gid, cfg, unit_qty, Some((refill_lvl, refill_px)), refill_side, reduce_only, allow_refill)) =
            target
        else {
            return;
        };

        if !allow_refill || !self.limits.live_trading {
            return;
        }
        let Some(venue) = self.venues.get(&cfg.venue) else {
            return;
        };
        let bbo = self
            .bbos
            .read()
            .get(&(cfg.venue, cfg.symbol.clone()))
            .copied()
            .unwrap_or_default();
        // Suppress crossing PostOnly in memory (never write junk rows to DB!)
        if cfg.policy == grid_core::OrderPolicy::PostOnly {
            let crosses = match refill_side {
                Side::Buy => bbo.ask > 0.0 && refill_px >= bbo.ask,
                Side::Sell => bbo.bid > 0.0 && refill_px <= bbo.bid,
            };
            if crosses {
                return;
            }
        }

        if !self.oms.try_claim_place(&gid, refill_lvl, refill_side) {
            return;
        }
        let spec = self.get_or_fallback_spec(cfg.venue, &cfg.symbol);
        let qty = floor_to_step(fill.qty.max(unit_qty), spec.qty_step);
        let cloid = self.oms.next_cloid(cfg.venue, &gid, refill_lvl);
        let out = venue
            .place_limit(PlaceLimitReq {
                symbol: cfg.symbol.clone(),
                side: refill_side,
                price: refill_px,
                qty,
                policy: cfg.policy,
                reduce_only,
                is_ioc: false,
                client_order_id: cloid,
            })
            .await;
        self.oms.release_place(&gid, refill_lvl, refill_side);
        if out.accepted {
            info!(
                "[{}] fast-path refill placed: {} {} @ {} (lvl {})",
                gid, refill_side, qty, refill_px, refill_lvl
            );
        }
    }

    pub async fn reconcile_all(&self) {
        // Always retry any unconfirmed pending overlay flattens first (including on Stopped grids & after restarts!)
        self.retry_pending_overlay_flattens().await;
        let active_venues: Vec<VenueId> = {
            let g = self.grids.read();
            let set: HashSet<VenueId> = g
                .values()
                .filter(|s| s.record.status.is_active())
                .map(|s| s.record.config.venue)
                .collect();
            set.into_iter().collect()
        };
        for vid in active_venues {
            self.reconcile_venue(vid).await;
        }
    }

    pub async fn retry_pending_overlay_flattens(&self) {
        let pending_ids: Vec<String> = {
            let g = self.grids.read();
            g.iter()
                .filter(|(_, s)| s.record.overlay_state.has_pending_flatten())
                .map(|(id, _)| id.clone())
                .collect()
        };
        for gid in pending_ids {
            self.retry_pending_overlay_flatten_for_grid(&gid).await;
        }
    }

    async fn retry_pending_overlay_flatten_for_grid(&self, grid_id: &str) -> bool {
        let pending = {
            let g = self.grids.read();
            g.get(grid_id).and_then(|st| {
                st.record
                    .overlay_state
                    .pending_flatten_venue
                    .zip(st.record.overlay_state.pending_flatten_symbol.clone())
                    .map(|(v, sym)| {
                        let rsn = st
                            .record
                            .overlay_state
                            .pending_flatten_reason
                            .clone()
                            .unwrap_or_else(|| "pending_overlay_flatten_retry".into());
                        (v, sym, rsn)
                    })
            })
        };
        let Some((ov_venue_id, ov_sym, reason)) = pending else {
            return true;
        };
        let outcome = if self.limits.live_trading {
            self.flatten_overlay_leg(grid_id, ov_venue_id, &ov_sym, &reason)
                .await
        } else {
            OverlayFlattenOutcome {
                confirmed_flat: true,
                last_known_qty: Some(0.0),
                error: None,
            }
        };
        let updated_rec = {
            let mut g = self.grids.write();
            let Some(st) = g.get_mut(grid_id) else {
                return true;
            };
            if outcome.confirmed_flat {
                st.record.overlay_state.live_qty = 0.0;
                st.record.overlay_state.live_avg_entry = 0.0;
                st.record.overlay_state.live_notional_usd = 0.0;
                st.record.overlay_state.live_unrealized_pnl_usd = 0.0;
                st.record.overlay_state.live_liq_price = None;
                st.record.overlay_state.live_adopted = false;
                st.record.overlay_state.pending_flatten_venue = None;
                st.record.overlay_state.pending_flatten_symbol = None;
                st.record.overlay_state.pending_flatten_reason = None;
                st.record.overlay_state.last_exec_error = None;
                if st.record.status == GridStatus::Stopped
                    || st.record.config.overlay.mode == OverlayMode::Off
                {
                    st.record.overlay_state.phase = OverlayPhase::Off;
                    st.record.overlay_state.target_notional_usd = 0.0;
                }
                st.record.overlay_state.last_reason =
                    format!("旧机动合约腿 ({ov_venue_id} {ov_sym}) 重试平仓已确认清零");
            } else {
                if let Some(rem) = outcome.last_known_qty {
                    st.record.overlay_state.live_qty = rem;
                }
                st.record.overlay_state.live_adopted = true;
                let err_msg = outcome
                    .error
                    .unwrap_or_else(|| "overlay_flatten_unconfirmed".into());
                st.record.overlay_state.last_exec_error = Some(err_msg.clone());
                st.record.overlay_state.last_reason = format!(
                    "旧机动腿 ({ov_venue_id} {ov_sym}) 平仓重试仍未确认，继续保留归属: {err_msg}"
                );
            }
            st.record.updated_ts = now_ms();
            st.record.clone()
        };
        let _ = self.store.upsert_grid(&updated_rec);
        if outcome.confirmed_flat {
            self.store.log_event(
                Some(grid_id),
                "info",
                "overlay_flatten_confirmed",
                &format!("旧实盘机动腿 {ov_venue_id} {ov_sym} 已确认平仓清零"),
                None,
            );
        }
        outcome.confirmed_flat
    }

    pub async fn reconcile_venue(&self, vid: VenueId) {
        let grid_ids: Vec<String> = {
            let g = self.grids.read();
            g.values()
                .filter(|s| s.record.config.venue == vid && s.record.status.is_active())
                .map(|s| s.record.config.id.clone())
                .collect()
        };
        for gid in grid_ids {
            self.reconcile_grid(&gid).await;
        }
    }

    /// Core self-healing convergence pass for one grid.
    pub async fn reconcile_grid(&self, grid_id: &str) {
        let (cfg, levels, unit_qty, prev_status, shifts_done, prev_pos) = {
            let guard = self.grids.read();
            let Some(st) = guard.get(grid_id) else {
                return;
            };
            if !st.record.status.is_active() {
                return;
            }
            (
                st.record.config.clone(),
                st.levels.clone(),
                st.record.effective_qty_per_grid,
                st.record.status,
                st.record.trailing_shifts_done,
                st.last_known_pos,
            )
        };
        let Some(venue) = self.venues.get(&cfg.venue) else {
            return;
        };

        // 1. Fetch exchange truth (account snapshot + open orders + BBO)
        let acct_res = venue.fetch_account_snapshot().await;
        let open_res = venue.fetch_open_orders(Some(&cfg.symbol)).await;
        let bbo_res = venue.fetch_bbo(&cfg.symbol).await;

        let (acct, open_orders, bbo) = match (acct_res, open_res, bbo_res) {
            (Ok(a), Ok(o), Ok(b)) if b.is_valid() => (a, o, b),
            (a_r, o_r, b_r) => {
                let err_msg = format!(
                    "acct={} open={} bbo={}",
                    a_r.err().map(|e| e.to_string()).unwrap_or_else(|| "ok".into()),
                    o_r.err().map(|e| e.to_string()).unwrap_or_else(|| "ok".into()),
                    b_r.err().map(|e| e.to_string()).unwrap_or_else(|| "ok".into()),
                );
                self.mark_degraded(grid_id, &err_msg);
                return;
            }
        };

        self.accounts.write().insert(cfg.venue, acct.clone());
        let spec = self.get_or_fallback_spec(cfg.venue, &cfg.symbol);
        let pos_snap = acct.positions.get(&cfg.symbol);
        let exchange_pos = pos_snap.map(|p| p.qty).unwrap_or(0.0);
        let mark = bbo.reference_price();

        // 2. Check sustained Soft-Stop breach (works on ALL 5 venues!)
        if cfg.stop_mode == StopMode::SoftStop {
            let breached = match cfg.direction {
                GridDirection::Long => cfg.stop_lower_price.map(|s| mark <= s).unwrap_or(false),
                GridDirection::Short => cfg.stop_upper_price.map(|s| mark >= s).unwrap_or(false),
                GridDirection::Neutral => {
                    cfg.stop_lower_price.map(|s| mark <= s).unwrap_or(false)
                        || cfg.stop_upper_price.map(|s| mark >= s).unwrap_or(false)
                }
            };
            if breached {
                let confirmed = {
                    let mut guard = self.grids.write();
                    if let Some(st) = guard.get_mut(grid_id) {
                        let onset = *st.soft_stop_breach_since.get_or_insert_with(Instant::now);
                        onset.elapsed() >= Duration::from_secs(cfg.soft_stop_confirm_secs)
                    } else {
                        false
                    }
                };
                if confirmed {
                    let _ = self
                        .stop_grid(grid_id, true, &format!("soft_stop_triggered@mark={mark:.4}"))
                        .await;
                    return;
                }
            } else if let Some(st) = self.grids.write().get_mut(grid_id) {
                st.soft_stop_breach_since = None;
            }
        }

        // 3. Evaluate Dynamic Trailing Shift (TrailingUp / TrailingDown / TrailingBoth)
        let (cfg, levels) = if let Some(shift) =
            evaluate_trailing_shift(&cfg, &spec, mark, shifts_done)
        {
            let mut updated_cfg = cfg.clone();
            updated_cfg.lower_price = shift.new_lower;
            updated_cfg.upper_price = shift.new_upper;
            if shift.new_stop_lower.is_some() {
                updated_cfg.stop_lower_price = shift.new_stop_lower;
            }
            if shift.new_stop_upper.is_some() {
                updated_cfg.stop_upper_price = shift.new_stop_upper;
            }
            if let Ok(new_levels) = build_ladder(
                updated_cfg.lower_price,
                updated_cfg.upper_price,
                updated_cfg.grid_count,
                updated_cfg.spacing,
                &spec,
            ) {
                let rec = {
                    let mut guard = self.grids.write();
                    if let Some(st) = guard.get_mut(grid_id) {
                        st.record.config = updated_cfg.clone();
                        st.record.trailing_shifts_done += shift.steps;
                        st.record.updated_ts = now_ms();
                        st.levels = new_levels.clone();
                        let new_p = nearest_level_index(&new_levels, mark);
                        st.anchor_level = Some(new_p);
                        st.record.anchor_level = Some(new_p);
                        Some(st.record.clone())
                    } else {
                        None
                    }
                };
                if let Some(r) = rec {
                    let _ = self.store.upsert_grid(&r);
                    let msg = format!(
                        "Trailing shift ({:+}) -> [{}, {}] (mark={:.4}, total_shifts={})",
                        shift.direction * (shift.steps as i32),
                        r.config.lower_price,
                        r.config.upper_price,
                        mark,
                        r.trailing_shifts_done
                    );
                    self.store
                        .log_event(Some(grid_id), "info", "trailing_shifted", &msg, None);
                    self.alerter
                        .notify(&format!("trail:{grid_id}"), "info", &format!("Grid {grid_id} Trailing Shift"), &msg);
                }
                (updated_cfg, new_levels)
            } else {
                (cfg, levels)
            }
        } else {
            (cfg, levels)
        };

        // 4. Out-of-Range StopFlat check (if user explicitly picked StopFlat)
        let out_of_range = mark < cfg.lower_price || mark > cfg.upper_price;
        if out_of_range && cfg.out_of_range == OutOfRangeMode::StopFlat {
            let confirmed = {
                let mut guard = self.grids.write();
                if let Some(st) = guard.get_mut(grid_id) {
                    let onset = *st.out_of_range_breach_since.get_or_insert_with(Instant::now);
                    onset.elapsed() >= Duration::from_secs(cfg.soft_stop_confirm_secs)
                } else {
                    false
                }
            };
            if confirmed {
                let _ = self
                    .stop_grid(grid_id, true, &format!("out_of_range_stop_flat@mark={mark:.4}"))
                    .await;
                return;
            }
        } else if let Some(st) = self.grids.write().get_mut(grid_id) {
            st.out_of_range_breach_since = None;
        }

        // 4.5. Optional Trailing Take-Profit (#8): when profitable runner breaks favorably beyond bounds
        if let Some(ttp_pct) = cfg.trailing_tp_pct {
            if ttp_pct > 0.05 && exchange_pos.abs() > spec.min_qty {
                let favorable_breakout = match cfg.direction {
                    GridDirection::Long => exchange_pos > 0.0 && mark > cfg.upper_price,
                    GridDirection::Short => exchange_pos < 0.0 && mark < cfg.lower_price,
                    GridDirection::Neutral => false,
                };
                if favorable_breakout {
                    let triggered = {
                        let mut guard = self.grids.write();
                        if let Some(st) = guard.get_mut(grid_id) {
                            let peak = match cfg.direction {
                                GridDirection::Long => {
                                    let p = st.trailing_tp_peak.unwrap_or(mark).max(mark);
                                    st.trailing_tp_peak = Some(p);
                                    p
                                }
                                _ => {
                                    let p = st.trailing_tp_peak.unwrap_or(mark).min(mark);
                                    st.trailing_tp_peak = Some(p);
                                    p
                                }
                            };
                            let pullback_pct = match cfg.direction {
                                GridDirection::Long => (peak - mark) / peak * 100.0,
                                _ => (mark - peak) / peak * 100.0,
                            };
                            pullback_pct >= ttp_pct
                        } else {
                            false
                        }
                    };
                    if triggered && self.limits.live_trading {
                        let _ = self
                            .stop_grid(
                                grid_id,
                                true,
                                &format!("trailing_tp_triggered(pullback>={:.2}%@mark={:.4})", ttp_pct, mark),
                            )
                            .await;
                        return;
                    }
                } else if let Some(st) = self.grids.write().get_mut(grid_id) {
                    st.trailing_tp_peak = None;
                }
            }
        }

        // 5. Evaluate Soft Guards -> RUNNING vs HOLDING_ONLY (NEVER pauses/cancels TP exits!)
        let margin_tight = acct.free_margin_usd < cfg.min_free_margin_usd;
        let liq_tight = pos_snap
            .and_then(|p| p.liquidation_price)
            .map(|liq| ((mark - liq).abs() / mark) * 100.0 < cfg.min_liq_distance_pct)
            .unwrap_or(false);

        // #1 Portfolio-level TWE & free-margin safety guard (across all grids sharing this venue!)
        let portfolio_block_reason = {
            let guard = self.grids.read();
            let v_grids: Vec<&GridRecord> = guard
                .values()
                .filter(|s| s.record.config.venue == cfg.venue && s.record.status != GridStatus::Stopped)
                .map(|s| &s.record)
                .collect();
            let pr = evaluate_portfolio_risk(
                &acct,
                &v_grids,
                self.limits.max_venue_twe,
                self.limits.min_venue_free_margin_ratio,
            );
            if pr.entries_blocked {
                pr.block_reason
            } else {
                None
            }
        };

        // #2 Funding-aware guard
        let funding_block_reason = cfg.max_adverse_funding_apr.and_then(|max_f| {
            let f_apr = self
                .tickers
                .read()
                .get(&(cfg.venue, cfg.symbol.clone()))
                .map(|m| m.funding_apr_pct)?;
            let adverse = match cfg.direction {
                GridDirection::Long => f_apr,
                GridDirection::Short => -f_apr,
                GridDirection::Neutral => f_apr.abs(),
            };
            if adverse > max_f {
                Some(format!(
                    "adverse_funding_guard({:+.1}% APR > {:.1}%)",
                    f_apr, max_f
                ))
            } else {
                None
            }
        });

        // #4/#6 Trend / Knife-catching guard (ADX + 3-bar flash move)
        let trend_block_reason = if cfg.trend_pause_enabled {
            self.regimes
                .read()
                .get(&(cfg.venue, cfg.symbol.clone()))
                .and_then(|m| {
                    check_trend_pause(
                        cfg.direction,
                        m,
                        cfg.adx_pause_threshold,
                        cfg.flash_drop_pause_pct,
                    )
                })
        } else {
            None
        };

        // Scheme 1 Live overlay protective entry-pause guard (never alters live grid orders in Shadow mode!)
        let overlay_pause_reason = if cfg.overlay.mode == OverlayMode::Live
            && cfg.overlay.protective_hedge_enabled
        {
            self.grids
                .read()
                .get(grid_id)
                .and_then(|st| {
                    if st.record.overlay_state.suggest_pause_grid_entries {
                        Some("overlay_protective_pause_entries(破位保护期暂停主网接飞刀)".into())
                    } else {
                        None
                    }
                })
        } else {
            None
        };

        // Unexpected external position drift check
        let pos_drift_large =
            (exchange_pos - prev_pos).abs() > (unit_qty * 1.5).max(spec.min_qty * 2.0)
                && self.grids.read().get(grid_id).map(|s| s.last_reconcile_ts > 0).unwrap_or(false);
        let drift_hold = pos_drift_large && cfg.drift_policy == DriftPolicy::HoldEntriesAlert;
        if pos_drift_large {
            let msg = format!(
                "Exchange position drifted from {:.6} to {:.6} {} (policy={:?})",
                prev_pos, exchange_pos, cfg.symbol, cfg.drift_policy
            );
            self.store
                .log_event(Some(grid_id), "warn", "position_drift", &msg, None);
            self.alerter.notify(
                &format!("drift:{grid_id}"),
                "warn",
                &format!("Grid {grid_id} Position Drift"),
                &msg,
            );
        }

        let hold_reason = if out_of_range {
            Some(format!(
                "out_of_range(mark={:.4}, bounds=[{}, {}])",
                mark, cfg.lower_price, cfg.upper_price
            ))
        } else if let Some(pr_msg) = portfolio_block_reason {
            self.alerter.notify(
                &format!("portfolio:{}:{}", cfg.venue, grid_id),
                "warn",
                &format!("Portfolio Risk Guard on {}", cfg.venue),
                &pr_msg,
            );
            Some(pr_msg)
        } else if margin_tight {
            Some(format!(
                "low_free_margin({:.2} < {:.2} USD)",
                acct.free_margin_usd, cfg.min_free_margin_usd
            ))
        } else if liq_tight {
            Some("liq_distance_below_guard".into())
        } else if let Some(fr_msg) = funding_block_reason {
            Some(fr_msg)
        } else if let Some(tr_msg) = trend_block_reason {
            Some(tr_msg)
        } else if let Some(ov_msg) = overlay_pause_reason {
            Some(ov_msg)
        } else if drift_hold {
            Some("external_position_drift".into())
        } else {
            None
        };

        let next_status = if hold_reason.is_some() {
            GridStatus::HoldingOnly
        } else {
            GridStatus::Running
        };

        if next_status != prev_status {
            let rec = {
                let mut guard = self.grids.write();
                if let Some(st) = guard.get_mut(grid_id) {
                    st.record.status = next_status;
                    st.record.status_reason = hold_reason.clone();
                    st.record.updated_ts = now_ms();
                    st.degraded_since = None;
                    Some(st.record.clone())
                } else {
                    None
                }
            };
            if let Some(r) = rec {
                let _ = self.store.upsert_grid(&r);
                let msg = format!(
                    "Status {} -> {} ({})",
                    prev_status.as_str(),
                    next_status.as_str(),
                    hold_reason.as_deref().unwrap_or("recovered")
                );
                self.store
                    .log_event(Some(grid_id), "info", "status_changed", &msg, None);
                if next_status == GridStatus::HoldingOnly {
                    self.alerter.notify(
                        &format!("hold:{grid_id}"),
                        "info",
                        &format!("Grid {grid_id} entered HOLDING_ONLY"),
                        &msg,
                    );
                } else if prev_status == GridStatus::Degraded {
                    self.alerter.notify(
                        &format!("healed:{grid_id}"),
                        "info",
                        &format!("Grid {grid_id} self-healed to RUNNING"),
                        &msg,
                    );
                }
            }
        }

        // 6. Compute pure Desired-State Orders with sticky anchor (zero midpoint churn!)
        let allow_entries = next_status == GridStatus::Running;
        let prev_anchor = self
            .grids
            .read()
            .get(grid_id)
            .and_then(|s| s.anchor_level);
        let pivot = resolve_sticky_pivot(&levels, bbo, &open_orders, spec.tick_size, prev_anchor);
        let anchor_changed = {
            let mut guard = self.grids.write();
            if let Some(st) = guard.get_mut(grid_id) {
                let changed = st.record.anchor_level != Some(pivot);
                st.anchor_level = Some(pivot);
                st.record.anchor_level = Some(pivot);
                if changed {
                    Some(st.record.clone())
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(r) = anchor_changed {
            let _ = self.store.upsert_grid(&r);
        }
        let desired = compute_desired_orders_at_pivot(
            &cfg,
            &levels,
            unit_qty,
            &spec,
            bbo,
            exchange_pos,
            allow_entries,
            pivot,
        );

        let exclusive_symbol = {
            let g = self.grids.read();
            let same_sym_count = g
                .values()
                .filter(|s| {
                    s.record.config.venue == cfg.venue
                        && s.record.config.symbol == cfg.symbol
                        && s.record.status != GridStatus::Stopped
                })
                .count();
            same_sym_count <= 1 || !venue.supports_client_order_id()
        };

        let diff = reconcile_orders(
            &cfg,
            &spec,
            &desired,
            &open_orders,
            exchange_pos,
            exclusive_symbol,
        );

        // 7. Execute minimal Diff (ONLY if live_trading=true!)
        if self.limits.live_trading {
            for o in &diff.to_cancel {
                if !self.oms.try_claim_cancel(&o.order_id) {
                    continue;
                }
                if let Err(e) = venue
                    .cancel_order(&cfg.symbol, &o.order_id, o.client_order_id.as_deref())
                    .await
                {
                    warn!("[{grid_id}] cancel {} failed (will retry next tick): {e}", o.order_id);
                }
                self.oms.release_cancel(&o.order_id);
            }

            // Cap placements per reconcile cycle to keep rate limits calm & responsive
            for d in diff.to_place.iter().take(12) {
                if !self.oms.try_claim_place(grid_id, d.level_index, d.side) {
                    continue;
                }
                let cloid = self.oms.next_cloid(cfg.venue, grid_id, d.level_index);
                let out = venue
                    .place_limit(PlaceLimitReq {
                        symbol: cfg.symbol.clone(),
                        side: d.side,
                        price: d.price,
                        qty: d.qty,
                        policy: cfg.policy,
                        reduce_only: d.reduce_only,
                        is_ioc: false,
                        client_order_id: cloid,
                    })
                    .await;
                self.oms.release_place(grid_id, d.level_index, d.side);
                if out.rate_limited {
                    warn!("[{grid_id}] rate limited during reconcile placement; deferring remainder");
                    break;
                }
                if !out.accepted && !out.post_only_rejected {
                    warn!(
                        "[{grid_id}] place {} {} @ {} failed: {:?}",
                        d.side, d.qty, d.price, out.error
                    );
                }
            }

            // Reconcile native stop if applicable
            if let Some(stop_act) = diff.native_stop {
                match stop_act {
                    NativeStopAction::None => {}
                    NativeStopAction::CancelAll { cancel_order_ids } => {
                        for oid in cancel_order_ids {
                            let _ = venue.cancel_order(&cfg.symbol, &oid, None).await;
                        }
                    }
                    NativeStopAction::Place {
                        side,
                        trigger_price,
                        qty,
                    } => {
                        let cloid = self.oms.next_cloid(cfg.venue, grid_id, 999);
                        let out = venue
                            .place_native_stop(PlaceNativeStopReq {
                                symbol: cfg.symbol.clone(),
                                side,
                                trigger_price,
                                qty,
                                client_order_id: cloid,
                            })
                            .await;
                        if !out.accepted {
                            warn!("[{grid_id}] native stop place failed (will retry): {:?}", out.error);
                        }
                    }
                    NativeStopAction::Replace {
                        cancel_order_ids,
                        side,
                        trigger_price,
                        qty,
                    } => {
                        for oid in cancel_order_ids {
                            let _ = venue.cancel_order(&cfg.symbol, &oid, None).await;
                        }
                        let cloid = self.oms.next_cloid(cfg.venue, grid_id, 999);
                        let out = venue
                            .place_native_stop(PlaceNativeStopReq {
                                symbol: cfg.symbol.clone(),
                                side,
                                trigger_price,
                                qty,
                                client_order_id: cloid,
                            })
                            .await;
                        if !out.accepted {
                            warn!("[{grid_id}] native stop replace failed (will retry): {:?}", out.error);
                        }
                    }
                }
            }
        }

        // 7.5. Optional #3 Passivbot-style Auto-Unstuck (strictly opt-in, profit-funded gradual trim!)
        if self.limits.live_trading
            && cfg.unstuck_enabled
            && next_status == GridStatus::HoldingOnly
            && out_of_range
            && exchange_pos.abs() > spec.min_qty * 2.0
        {
            if let Some(ps) = pos_snap.as_ref() {
                if ps.unrealized_pnl < -1.0 && ps.entry_price > 0.0 {
                    let (can_trim, avail_budget_usd) = {
                        let guard = self.grids.read();
                        let venue_realized: f64 = guard
                            .values()
                            .filter(|s| s.record.config.venue == cfg.venue)
                            .map(|s| s.record.realized_pnl_usd.max(0.0))
                            .sum();
                        let st = guard.get(grid_id);
                        let cooldown_ok = st
                            .and_then(|s| s.last_unstuck_at)
                            .map(|t| t.elapsed() >= Duration::from_secs(cfg.unstuck_cooldown_secs.max(60)))
                            .unwrap_or(true);
                        let spent = st.map(|s| s.record.unstuck_realized_loss_usd).unwrap_or(0.0);
                        let pool = venue_realized * (cfg.unstuck_budget_pct.clamp(5.0, 100.0) / 100.0);
                        let avail = (pool - spent).max(0.0);
                        (cooldown_ok && avail >= 1.0, avail)
                    };

                    if can_trim {
                        let loss_per_unit = (ps.entry_price - mark).abs().max(1e-6);
                        let max_trim_loss = avail_budget_usd
                            .min(cfg.total_margin_usd * (cfg.unstuck_loss_cap_pct.clamp(0.5, 20.0) / 100.0));
                        let raw_qty = (max_trim_loss / loss_per_unit)
                            .min(unit_qty)
                            .min(exchange_pos.abs() * 0.25);
                        let trim_qty = floor_to_step(raw_qty, spec.qty_step);
                        if trim_qty >= spec.min_qty && trim_qty * mark >= spec.min_notional {
                            let trim_side = if exchange_pos > 0.0 { Side::Sell } else { Side::Buy };
                            let trim_px = if trim_side == Side::Sell {
                                if bbo.ask > 0.0 { bbo.ask } else { mark }
                            } else if bbo.bid > 0.0 {
                                bbo.bid
                            } else {
                                mark
                            };
                            let cloid = self.oms.next_cloid(cfg.venue, grid_id, 998);
                            let out = venue
                                .place_limit(PlaceLimitReq {
                                    symbol: cfg.symbol.clone(),
                                    side: trim_side,
                                    price: trim_px,
                                    qty: trim_qty,
                                    reduce_only: true,
                                    policy: OrderPolicy::Gtc,
                                    is_ioc: false,
                                    client_order_id: cloid,
                                })
                                .await;
                            if out.accepted {
                                let est_loss = trim_qty * loss_per_unit;
                                let rec_opt = {
                                    let mut guard = self.grids.write();
                                    if let Some(st) = guard.get_mut(grid_id) {
                                        st.last_unstuck_at = Some(Instant::now());
                                        st.record.unstuck_realized_loss_usd += est_loss;
                                        st.record.updated_ts = now_ms();
                                        Some(st.record.clone())
                                    } else {
                                        None
                                    }
                                };
                                if let Some(r) = rec_opt {
                                    let _ = self.store.upsert_grid(&r);
                                }
                                let msg = format!(
                                    "Auto-Unstuck trim {} {:.6} {} @ {:.4} (est_loss=${:.2}, funded by venue profit pool)",
                                    trim_side, trim_qty, cfg.symbol, trim_px, est_loss
                                );
                                self.store.log_event(Some(grid_id), "info", "unstuck_trim", &msg, None);
                                self.alerter.notify(
                                    &format!("unstuck:{grid_id}"),
                                    "info",
                                    &format!("Grid {grid_id} Auto-Unstuck Trim"),
                                    &msg,
                                );
                            }
                        }
                    }
                }
            }
        }

        // Refresh local open-orders snapshot for UI
        let refreshed_orders = if self.limits.live_trading
            && (!diff.to_cancel.is_empty() || !diff.to_place.is_empty())
        {
            venue
                .fetch_open_orders(Some(&cfg.symbol))
                .await
                .unwrap_or(open_orders)
        } else {
            open_orders
        };

        let now = now_ms();
        if let Some(st) = self.grids.write().get_mut(grid_id) {
            st.open_orders = refreshed_orders.clone();
            st.last_known_pos = exchange_pos;
            st.last_reconcile_ts = now;
            st.suppressed_levels = diff.suppressed_count;
            st.degraded_since = None;
        }
        let _ = self.store.replace_open_orders(grid_id, &refreshed_orders);

        // Scheme 1 Dynamic Perp Overlay (Shadow monitor + Live cross-venue execution + conflict guard + TG push)
        self.evaluate_grid_overlay(grid_id, &cfg, &levels, unit_qty, exchange_pos, mark)
            .await;
    }

    fn mark_degraded(&self, grid_id: &str, err_msg: &str) {
        let mut should_alert = false;
        let rec = {
            let mut guard = self.grids.write();
            let Some(st) = guard.get_mut(grid_id) else {
                return;
            };
            let onset = *st.degraded_since.get_or_insert_with(Instant::now);
            if onset.elapsed() >= Duration::from_secs(self.limits.degraded_alert_after_secs) {
                should_alert = true;
            }
            if st.record.status != GridStatus::Degraded {
                st.record.status = GridStatus::Degraded;
                st.record.status_reason = Some(err_msg.chars().take(160).collect());
                st.record.updated_ts = now_ms();
                Some(st.record.clone())
            } else {
                None
            }
        };
        if let Some(r) = rec {
            let _ = self.store.upsert_grid(&r);
            self.store.log_event(
                Some(grid_id),
                "warn",
                "degraded",
                &format!("Transient read/stream error (orders preserved, auto-retrying): {err_msg}"),
                None,
            );
        }
        if should_alert {
            self.alerter.notify(
                &format!("degraded:{grid_id}"),
                "warn",
                &format!("Grid {grid_id} DEGRADED > {}s", self.limits.degraded_alert_after_secs),
                err_msg,
            );
        }
    }

    async fn flatten_symbol_cleanly(&self, venue: &Arc<dyn GridVenue>, symbol: &str, grid_id: &str) {
        let spec = self.get_or_fallback_spec(venue.venue_id(), symbol);
        for attempt in 1..=5 {
            let Ok(acct) = venue.fetch_account_snapshot().await else {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            };
            let qty = acct.positions.get(symbol).map(|p| p.qty).unwrap_or(0.0);
            if qty.abs() < spec.min_qty {
                info!("[{grid_id}] flatten complete (residual={qty})");
                return;
            }
            let bbo = venue.fetch_bbo(symbol).await.unwrap_or_default();
            let ref_px = bbo.reference_price();
            if ref_px <= 0.0 {
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            let (side, limit_px) = if qty > 0.0 {
                (Side::Sell, ref_px * 0.985)
            } else {
                (Side::Buy, ref_px * 1.015)
            };
            let clean_qty = floor_to_step(qty.abs(), spec.qty_step);
            let cloid = self.oms.next_cloid(venue.venue_id(), grid_id, 998);
            let out = venue
                .place_limit(PlaceLimitReq {
                    symbol: symbol.to_string(),
                    side,
                    price: limit_px,
                    qty: clean_qty,
                    policy: grid_core::OrderPolicy::Gtc,
                    reduce_only: true,
                    is_ioc: true,
                    client_order_id: cloid,
                })
                .await;
            info!(
                "[{grid_id}] flatten attempt {attempt}: {} {} @ {:.4} -> accepted={} filled={}",
                side, clean_qty, limit_px, out.accepted, out.filled_qty
            );
            tokio::time::sleep(Duration::from_millis(800)).await;
        }
    }

    // =========================================================================
    // Async Best-Effort Accounting Plane (NEVER blocks trading!)
    // =========================================================================

    pub async fn run_accounting_sync(&self) {
        let since_ms = now_ms() - 48 * 3600 * 1000;
        for (vid, venue) in &self.venues {
            let has_creds = venue.has_credentials();
            let had_acct = self.accounts.read().contains_key(vid);
            if !has_creds && !had_acct {
                continue;
            }
            let mut delayed = false;
            match venue.fetch_account_snapshot().await {
                Ok(snap) => {
                    self.accounts.write().insert(*vid, snap.clone());
                    let _ = self.store.record_equity(&snap);
                }
                Err(_) => {
                    delayed = true;
                }
            }
            if !has_creds {
                self.accounting_delayed.write().insert(*vid, delayed);
                continue;
            }
            match venue.fetch_funding_payments(None, since_ms).await {
                Ok(payments) => {
                    for p in payments {
                        // Attribute to matching active main grid OR active Live overlay leg on this venue+symbol
                        let (matching_gid, is_overlay_leg) = {
                            let g = self.grids.read();
                            if let Some(main_gid) = g
                                .values()
                                .find(|s| {
                                    s.record.config.venue == *vid
                                        && s.record.config.symbol == p.symbol
                                        && s.record.status != GridStatus::Stopped
                                })
                                .map(|s| s.record.config.id.clone())
                            {
                                (Some(main_gid), false)
                            } else {
                                let p_base = Self::extract_base_asset(&p.symbol);
                                let ov_gid = g
                                    .values()
                                    .find(|s| {
                                        s.record.status != GridStatus::Stopped
                                            && s.record.config.overlay.mode == OverlayMode::Live
                                            && s.record.config.overlay.venue == Some(*vid)
                                            && (s
                                                .record
                                                .overlay_state
                                                .resolved_symbol
                                                .as_deref()
                                                == Some(p.symbol.as_str())
                                                || Self::extract_base_asset(
                                                    &s.record.config.symbol,
                                                ) == p_base)
                                    })
                                    .map(|s| s.record.config.id.clone());
                                (ov_gid, true)
                            }
                        };
                        if self
                            .store
                            .insert_funding(matching_gid.as_deref(), &p)
                            .unwrap_or(false)
                        {
                            if let Some(gid) = matching_gid {
                                let rec = {
                                    let mut guard = self.grids.write();
                                    guard.get_mut(&gid).map(|st| {
                                        if is_overlay_leg {
                                            st.record.overlay_state.live_funding_usd += p.amount_usd;
                                        } else {
                                            st.record.total_funding_usd += p.amount_usd;
                                        }
                                        st.record.updated_ts = now_ms();
                                        st.record.clone()
                                    })
                                };
                                if let Some(r) = rec {
                                    let _ = self.store.upsert_grid(&r);
                                }
                            }
                        }
                    }
                }
                Err(_) => {
                    // Accounting-only error: flag UI badge, NEVER touch trading status!
                    delayed = true;
                }
            }
            self.accounting_delayed.write().insert(*vid, delayed);
        }
    }

    // =========================================================================
    // #2/#4/#5/#6 Market Intelligence, Grid Opportunity Scanner, Recommend & Backtest
    // =========================================================================

    fn extract_base_asset(symbol: &str) -> String {
        let s = symbol.trim().to_ascii_uppercase();
        let s = s.strip_suffix(".P").unwrap_or(&s);
        let s = s.strip_suffix("-PERP").unwrap_or(s);
        let s = s.strip_suffix("-USD").unwrap_or(s);
        let s = s.strip_suffix("-USDC").unwrap_or(s);
        let s = s.strip_suffix("USDT").unwrap_or(s);
        s.to_string()
    }

    pub async fn fetch_candles_with_fallback(
        &self,
        venue: VenueId,
        symbol: &str,
        interval: &str,
        limit: usize,
    ) -> Result<Vec<Candle>> {
        if let Some(v) = self.venues.get(&venue) {
            if let Ok(c) = v.fetch_candles(symbol, interval, limit).await {
                if c.len() >= 10 {
                    return Ok(c);
                }
            }
        }
        // Cross-venue fallback by base asset (e.g. Lighter/Arcus/Ondo -> Hyperliquid / Bulk klines)
        let base = Self::extract_base_asset(symbol);
        if let Some(hl) = self.venues.get(&VenueId::Hyperliquid) {
            if let Ok(c) = hl.fetch_candles(&base, interval, limit).await {
                if c.len() >= 10 {
                    return Ok(c);
                }
            }
        }
        if let Some(bulk) = self.venues.get(&VenueId::Bulk) {
            let bulk_sym = format!("{base}-USD");
            if let Ok(c) = bulk.fetch_candles(&bulk_sym, interval, limit).await {
                if c.len() >= 10 {
                    return Ok(c);
                }
            }
        }
        Err(anyhow!(
            "no historical candles available for {} {} ({interval})",
            venue,
            symbol
        ))
    }

    /// Background market scanner: fetches live funding & 24h volumes across venues,
    /// updates RegimeMetrics for all active grids, and ranks top grid opportunities!
    pub async fn refresh_market_intel(&self) {
        let mut all_tickers: Vec<MarketSnapshotMeta> = Vec::new();
        for (vid, venue) in &self.venues {
            if let Ok(list) = venue.fetch_market_tickers().await {
                if !list.is_empty() {
                    let mut tg = self.tickers.write();
                    for item in &list {
                        tg.insert((*vid, item.symbol.clone()), item.clone());
                    }
                    all_tickers.extend(list);
                }
            }
        }

        // 1. Always refresh 1h RegimeMetrics for all active grids (for ADX/flash-drop guard & UI)
        let active_pairs: Vec<(VenueId, String)> = {
            let g = self.grids.read();
            g.values()
                .filter(|s| s.record.status != GridStatus::Stopped)
                .map(|s| (s.record.config.venue, s.record.config.symbol.clone()))
                .collect()
        };
        let mut fetched_candles: HashMap<String, Vec<Candle>> = HashMap::new();
        for (vid, sym) in &active_pairs {
            let base = Self::extract_base_asset(sym);
            let candles = if let Some(cached) = fetched_candles.get(&base) {
                cached.clone()
            } else {
                match self.fetch_candles_with_fallback(*vid, sym, "1h", 260).await {
                    Ok(c) => {
                        fetched_candles.insert(base, c.clone());
                        c
                    }
                    Err(_) => continue,
                }
            };
            let metrics = compute_regime_metrics(&candles, 24.0);
            self.regimes
                .write()
                .insert((*vid, sym.clone()), metrics);
        }

        // 2. Score top liquid candidates across Bulk + Hyperliquid + Lighter (plus Sim if enabled)
        let mut shortlist: Vec<MarketSnapshotMeta> = Vec::new();
        // Include all Bulk tickers (curated 8 liquid markets)
        for t in all_tickers.iter().filter(|t| t.venue == VenueId::Bulk || t.venue == VenueId::Sim) {
            shortlist.push(t.clone());
        }
        // Include top 12 Hyperliquid tickers by 24h volume
        let mut hl_tickers: Vec<MarketSnapshotMeta> = all_tickers
            .iter()
            .filter(|t| t.venue == VenueId::Hyperliquid && t.volume_24h_usd >= 1_000_000.0)
            .cloned()
            .collect();
        hl_tickers.sort_by(|a, b| b.volume_24h_usd.total_cmp(&a.volume_24h_usd));
        hl_tickers.truncate(12);
        // Ensure BNB & PAXG are considered on HL if present
        for special in ["BNB", "PAXG"] {
            if !hl_tickers.iter().any(|t| t.symbol == special) {
                if let Some(m) = all_tickers
                    .iter()
                    .find(|t| t.venue == VenueId::Hyperliquid && t.symbol == special)
                {
                    hl_tickers.push(m.clone());
                }
            }
        }
        shortlist.extend(hl_tickers);

        // Include top 6 Lighter 0-fee major coins (using HL mark price if BBO not yet subscribed)
        for major in ["BTC", "ETH", "SOL", "HYPE", "BNB", "XRP"] {
            if let Some(mut lt) = all_tickers
                .iter()
                .find(|t| t.venue == VenueId::Lighter && t.symbol == major)
                .cloned()
            {
                if lt.mark_price <= 0.0 {
                    if let Some(hlm) = all_tickers
                        .iter()
                        .find(|t| t.venue == VenueId::Hyperliquid && t.symbol == major)
                    {
                        lt.mark_price = hlm.mark_price;
                        lt.change_24h_pct = hlm.change_24h_pct;
                        lt.volume_24h_usd = hlm.volume_24h_usd * 0.25;
                    }
                }
                if lt.mark_price > 0.0 {
                    shortlist.push(lt);
                }
            }
        }

        let mut scored: Vec<ScannerCandidate> = Vec::new();
        for meta in shortlist {
            let spec = self.get_or_fallback_spec(meta.venue, &meta.symbol);
            let base = Self::extract_base_asset(&meta.symbol);
            let candles = if let Some(cached) = fetched_candles.get(&base) {
                cached.clone()
            } else {
                match self
                    .fetch_candles_with_fallback(meta.venue, &meta.symbol, "1h", 168)
                    .await
                {
                    Ok(c) => {
                        fetched_candles.insert(base, c.clone());
                        c
                    }
                    Err(_) => continue,
                }
            };
            let cand = score_scanner_candidate(&meta, &candles, &spec);
            scored.push(cand);
        }
        scored.sort_by(|a, b| b.score.total_cmp(&a.score));
        *self.scanner.write() = scored;
        *self.scanner_updated_ts.write() = now_ms();
    }

    pub fn get_scanner(&self) -> (i64, Vec<ScannerCandidate>) {
        (*self.scanner_updated_ts.read(), self.scanner.read().clone())
    }

    pub async fn recommend_params(
        &self,
        venue: VenueId,
        symbol: &str,
        direction: GridDirection,
        days: u32,
    ) -> Result<GridRecommendation> {
        let spec = self.get_or_fallback_spec(venue, symbol);
        let limit = ((days.clamp(3, 30) as usize) * 24).min(720);
        let candles = self
            .fetch_candles_with_fallback(venue, symbol, "1h", limit)
            .await?;
        let funding_apr = self
            .tickers
            .read()
            .get(&(venue, symbol.to_string()))
            .map(|m| m.funding_apr_pct)
            .unwrap_or(0.0);
        Ok(recommend_grid_params(
            &candles,
            &spec,
            funding_apr,
            direction,
            24.0,
        ))
    }

    pub async fn run_backtest(&self, req: BacktestRequest) -> Result<BacktestResult> {
        let cfg = &req.config;
        let spec = self.get_or_fallback_spec(cfg.venue, &cfg.symbol);
        let interval = match req.interval.as_str() {
            "15m" => "15m",
            "4h" => "4h",
            _ => "1h",
        };
        let bars_per_day = match interval {
            "15m" => 96.0,
            "4h" => 6.0,
            _ => 24.0,
        };
        let limit = ((req.days.clamp(2, 30) as f64) * bars_per_day) as usize;
        let candles = self
            .fetch_candles_with_fallback(cfg.venue, &cfg.symbol, interval, limit.clamp(24, 900))
            .await?;
        let funding_apr = self
            .lookup_funding_apr(cfg.venue, &cfg.symbol)
            .unwrap_or(0.0);
        let hourly_rate = (funding_apr / 100.0) / (24.0 * 365.0);

        let compare_overlay = req.compare_overlay || cfg.overlay.mode != OverlayMode::Off;
        let overlay_funding_apr = if let Some(explicit) = req.overlay_funding_apr_pct {
            Some(explicit)
        } else if let Some(ov_venue) = cfg.overlay.venue {
            let ov_sym = self.resolve_overlay_symbol(
                ov_venue,
                &cfg.symbol,
                cfg.overlay.symbol.as_deref(),
            );
            self.lookup_funding_apr(ov_venue, &ov_sym)
        } else {
            None
        };

        Ok(run_historical_backtest_with_overlay(
            cfg,
            &spec,
            &candles,
            hourly_rate,
            bars_per_day,
            compare_overlay,
            overlay_funding_apr,
        ))
    }

    // =========================================================================
    // Scheme 1 Dynamic Perp Overlay: Validation, Conflict Guard, Shadow & Live Runner
    // =========================================================================

    async fn validate_overlay_config(
        &self,
        grid_id_opt: Option<&str>,
        cfg: &GridConfig,
        prev_live_owned: bool,
    ) -> Result<()> {
        let ov = &cfg.overlay;
        if ov.mode == OverlayMode::Off {
            return Ok(());
        }
        let Some(ov_venue) = ov.venue else {
            return Err(anyhow!(
                "开启方案一机动合约时，必须指定独立的机动合约交易所 (overlay.venue)"
            ));
        };
        if ov_venue == cfg.venue && ov_venue != VenueId::Sim {
            return Err(anyhow!(
                "机动合约交易所 ({ov_venue}) 不能与主网格交易所 ({}) 相同，必须物理分仓隔离",
                cfg.venue
            ));
        }
        if !(0.05..=0.95).contains(&ov.deadzone_inv_ratio) {
            return Err(anyhow!("overlay.deadzone_inv_ratio must be in [0.05, 0.95]"));
        }
        if !(0.10..=1.0).contains(&ov.max_hedge_ratio) {
            return Err(anyhow!("overlay.max_hedge_ratio must be in [0.10, 1.0]"));
        }
        if !(0.03..=0.50).contains(&ov.hysteresis_pct) {
            return Err(anyhow!("overlay.hysteresis_pct must be in [0.03, 0.50]"));
        }
        if !(0.2..=10.0).contains(&ov.oor_confirm_pct) {
            return Err(anyhow!("overlay.oor_confirm_pct must be in [0.2, 10.0]"));
        }

        if ov.mode == OverlayMode::Live {
            if !(1..=10).contains(&ov.leverage) {
                return Err(anyhow!("overlay.leverage must be in [1, 10]"));
            }
            if !(5.0..=200.0).contains(&ov.max_slippage_bps) {
                return Err(anyhow!("overlay.max_slippage_bps must be in [5, 200] bps"));
            }
            if ov.rebalance_cooldown_secs > 3600 {
                return Err(anyhow!("overlay.rebalance_cooldown_secs must be <= 3600"));
            }
            let ov_venue_impl = self.venues.get(&ov_venue).ok_or_else(|| {
                anyhow!("目标机动合约交易所 ({ov_venue}) 未在配置中启用，无法开启 Live 模式")
            })?;
            if !ov_venue_impl.has_credentials() {
                return Err(anyhow!(
                    "开启方案一实盘 (Live) 前，必须先为 {ov_venue} 配置实盘交易密钥"
                ));
            }
            let mut resolved_sym =
                self.resolve_overlay_symbol(ov_venue, &cfg.symbol, ov.symbol.as_deref());
            if !self
                .specs
                .read()
                .contains_key(&(ov_venue, resolved_sym.clone()))
            {
                let _ = ov_venue_impl.load_markets().await;
                resolved_sym =
                    self.resolve_overlay_symbol(ov_venue, &cfg.symbol, ov.symbol.as_deref());
            }
            if !self
                .specs
                .read()
                .contains_key(&(ov_venue, resolved_sym.clone()))
            {
                return Err(anyhow!(
                    "目标交易所 {ov_venue} 上未找到对应合约标的 {resolved_sym}，无法开启方案一 Live"
                ));
            }
            // Refresh target venue account snapshot so external-position conflict check uses live truth
            if let Ok(snap) = ov_venue_impl.fetch_account_snapshot().await {
                self.accounts.write().insert(ov_venue, snap);
            }
            if let Some(conflict) = self.check_overlay_conflict(
                grid_id_opt.unwrap_or(""),
                cfg,
                ov_venue,
                &resolved_sym,
                prev_live_owned,
            ) {
                return Err(anyhow!(
                    "跨引擎/持仓冲突拦截，无法开启方案一 Live: {conflict}"
                ));
            }
        }
        Ok(())
    }

    fn resolve_overlay_symbol(
        &self,
        overlay_venue: VenueId,
        grid_symbol: &str,
        explicit: Option<&str>,
    ) -> String {
        if let Some(s) = explicit {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
        let base = Self::extract_base_asset(grid_symbol);
        // Prefer exact catalog symbol loaded for overlay_venue
        {
            let specs = self.specs.read();
            if let Some(((_, sym), _)) = specs.iter().find(|((vid, _), sp)| {
                *vid == overlay_venue && Self::extract_base_asset(&sp.symbol) == base
            }) {
                return sym.clone();
            }
        }
        {
            let tickers = self.tickers.read();
            if let Some((_, sym)) = tickers
                .keys()
                .find(|(vid, sym)| *vid == overlay_venue && Self::extract_base_asset(sym) == base)
            {
                return sym.clone();
            }
        }
        match overlay_venue {
            VenueId::Bulk | VenueId::Sim => format!("{base}-USD"),
            _ => base,
        }
    }

    fn lookup_funding_apr(&self, venue: VenueId, symbol: &str) -> Option<f64> {
        let tickers = self.tickers.read();
        if let Some(m) = tickers.get(&(venue, symbol.to_string())) {
            return Some(m.funding_apr_pct);
        }
        let base = Self::extract_base_asset(symbol);
        tickers
            .iter()
            .find(|((vid, sym), _)| *vid == venue && Self::extract_base_asset(sym) == base)
            .map(|(_, m)| m.funding_apr_pct)
    }

    /// Multi-source cross-engine & cross-grid conflict guard for an overlay leg on `(overlay_venue, resolved_sym)`.
    /// When `is_live_owned == true`, an existing position matching `resolved_sym` on `overlay_venue` is
    /// recognized as this grid's own live overlay position rather than a foreign conflict.
    fn check_overlay_conflict(
        &self,
        grid_id: &str,
        cfg: &GridConfig,
        overlay_venue: VenueId,
        resolved_sym: &str,
        is_live_owned: bool,
    ) -> Option<String> {
        let base = Self::extract_base_asset(resolved_sym);
        if overlay_venue == cfg.venue && overlay_venue != VenueId::Sim {
            return Some(format!(
                "机动合约与主网格同在 {}，未实现物理隔离",
                overlay_venue
            ));
        }

        // 1. Check other grids in perp-grid-rs on same (overlay_venue, base)
        {
            let grids = self.grids.read();
            for (other_id, st) in grids.iter() {
                if other_id == grid_id {
                    continue;
                }
                if st.record.overlay_state.pending_flatten_venue == Some(overlay_venue) {
                    let pending_sym = st
                        .record
                        .overlay_state
                        .pending_flatten_symbol
                        .as_deref()
                        .unwrap_or(&st.record.config.symbol);
                    if Self::extract_base_asset(pending_sym) == base {
                        return Some(format!(
                            "其他网格 {other_id} 仍有待平仓确认的旧机动腿占用 {overlay_venue}:{base}"
                        ));
                    }
                }
                if st.record.status == GridStatus::Stopped {
                    continue;
                }
                if st.record.config.venue == overlay_venue
                    && Self::extract_base_asset(&st.record.config.symbol) == base
                {
                    return Some(format!(
                        "perp-grid-rs 已有活跃网格 {other_id} 占用 {overlay_venue}:{base}"
                    ));
                }
                if st.record.config.overlay.mode != OverlayMode::Off
                    && st.record.config.overlay.venue == Some(overlay_venue)
                    && Self::extract_base_asset(&st.record.config.symbol) == base
                {
                    return Some(format!(
                        "其他网格 {other_id} 的机动合约腿已占用 {overlay_venue}:{base}"
                    ));
                }
            }
        }

        // 2. Check live account position on this exact overlay_venue wallet.
        //    In Shadow mode (or unowned Live mode), any >$5 position is foreign;
        //    when `is_live_owned == true`, our own `resolved_sym` position is permitted!
        let grid_venue_eq = self.accounts.read().get(&overlay_venue).map(|a| a.equity_usd);
        if let Some(acct) = self.accounts.read().get(&overlay_venue) {
            for (pos_sym, pos) in &acct.positions {
                if Self::extract_base_asset(pos_sym) == base {
                    if is_live_owned && pos_sym == resolved_sym {
                        continue;
                    }
                    let px = if pos.mark_price > 0.0 {
                        pos.mark_price
                    } else {
                        pos.entry_price
                    };
                    let ntl = pos.qty.abs() * px;
                    if ntl > 5.0 {
                        return Some(format!(
                            "{overlay_venue} 账户已存在外部持仓 {pos_sym} ({:+.5}, 约 ${ntl:.1})",
                            pos.qty
                        ));
                    }
                }
            }
        }

        // Offline/Sim tests stay strictly hermetic
        if overlay_venue == VenueId::Sim {
            return None;
        }

        // 3. Check perp-arb-rs live carry_state.json (distinguishing dedicated vs shared wallets by equity)
        let arb_path = self.arb_carry_state_path.read().clone();
        if !arb_path.is_empty() {
            if let Ok(raw) = std::fs::read_to_string(&arb_path) {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                    let arb_aliases: &[&str] = match overlay_venue {
                        VenueId::Hyperliquid => &["hl-main", "entropy-io", "hyperliquid"],
                        VenueId::Lighter => &["lighter-main", "lighter"],
                        VenueId::LighterRh => &["lighter-rh", "lighter_rh"],
                        VenueId::Arcus => &["arcus"],
                        VenueId::Bulk => &["bulk"],
                        VenueId::Ondo => &["ondo"],
                        VenueId::Sim => &[],
                    };

                    // Detect if perp-grid-rs holds a dedicated wallet distinct from perp-arb-rs's pool
                    let wallet_clearly_isolated = grid_venue_eq
                        .and_then(|geq| {
                            val.get("pool_balances")
                                .and_then(|v| v.as_array())
                                .and_then(|arr| {
                                    arr.iter().find_map(|p| {
                                        let vn = p.get("venue").and_then(|x| x.as_str())?;
                                        if arb_aliases.contains(&vn) {
                                            p.get("equity_usd").and_then(|x| x.as_f64())
                                        } else {
                                            None
                                        }
                                    })
                                })
                                .map(|aeq| {
                                    (geq - aeq).abs() > 50.0
                                        && (geq - aeq).abs() / aeq.max(1.0) > 0.15
                                })
                        })
                        .unwrap_or(false);

                    if !wallet_clearly_isolated {
                        if let Some(positions) =
                            val.get("active_positions").and_then(|v| v.as_array())
                        {
                            for p in positions {
                                let sym = p.get("symbol").and_then(|x| x.as_str()).unwrap_or("");
                                if Self::extract_base_asset(sym) != base {
                                    continue;
                                }
                                let sv =
                                    p.get("short_venue").and_then(|x| x.as_str()).unwrap_or("");
                                let lv = p.get("long_venue").and_then(|x| x.as_str()).unwrap_or("");
                                if arb_aliases.contains(&sv) || arb_aliases.contains(&lv) {
                                    let ntl = p
                                        .get("notional_usd")
                                        .and_then(|x| x.as_f64())
                                        .unwrap_or(0.0);
                                    return Some(format!(
                                        "perp-arb-rs 正在 {overlay_venue} 持有 {base} 套利仓位 (${ntl:.0})"
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }

        // 4. Check perp-arb-rs shared-account vol exclusion table (`ignored_venue_symbols`) for Lighter/Arcus
        if matches!(
            overlay_venue,
            VenueId::Lighter | VenueId::LighterRh | VenueId::Arcus
        ) {
            let strat_path = self.arb_config_path.read().clone();
            if !strat_path.is_empty() {
                if let Ok(raw) = std::fs::read_to_string(&strat_path) {
                    let section_key = match overlay_venue {
                        VenueId::Lighter => "lighter-main",
                        VenueId::LighterRh => "lighter-rh",
                        VenueId::Arcus => "arcus",
                        _ => "",
                    };
                    for line in raw.lines() {
                        let trimmed = line.trim();
                        if trimmed.starts_with(section_key) && trimmed.contains('=') {
                            let quoted = format!("\"{base}\"");
                            if trimmed.contains(&quoted) {
                                return Some(format!(
                                    "共享账号 {overlay_venue}:{base} 已预留给 perp-vol-rs 刷量任务"
                                ));
                            }
                        }
                    }
                }
            }
        }

        None
    }

    /// Cleanly flattens a grid's live overlay leg on `ov_venue` using reduce-only IOC orders,
    /// recording realized PnL & fees onto `overlay_state` without touching other symbols.
    /// Returns an explicit outcome with confirmation status and last verified residual quantity.
    async fn flatten_overlay_leg(
        &self,
        grid_id: &str,
        ov_venue_id: VenueId,
        symbol: &str,
        reason: &str,
    ) -> OverlayFlattenOutcome {
        let Some(ov_venue) = self.venues.get(&ov_venue_id) else {
            return OverlayFlattenOutcome {
                confirmed_flat: false,
                last_known_qty: None,
                error: Some(format!("overlay venue {ov_venue_id} not configured")),
            };
        };
        let spec = self.get_or_fallback_spec(ov_venue_id, symbol);
        let _ = ov_venue.cancel_all(Some(symbol)).await;
        let mut last_known_qty: Option<f64> = None;
        let mut last_err: Option<String> = None;

        for attempt in 1..=5 {
            let acct = match ov_venue.fetch_account_snapshot().await {
                Ok(a) => a,
                Err(e) => {
                    last_err = Some(format!("fetch_account_snapshot failed: {e}"));
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            };
            self.accounts.write().insert(ov_venue_id, acct.clone());
            let pos_opt = acct.positions.get(symbol).cloned();
            let qty = pos_opt.as_ref().map(|p| p.qty).unwrap_or(0.0);
            last_known_qty = Some(qty);
            if qty.abs() < spec.min_qty {
                info!("[{grid_id}] overlay flatten complete on {ov_venue_id}:{symbol} (residual={qty})");
                return OverlayFlattenOutcome {
                    confirmed_flat: true,
                    last_known_qty: Some(0.0),
                    error: None,
                };
            }
            let entry_px = pos_opt.as_ref().map(|p| p.entry_price).unwrap_or(0.0);
            let bbo = ov_venue.fetch_bbo(symbol).await.unwrap_or_default();
            let ref_px = bbo.reference_price();
            if ref_px <= 0.0 {
                last_err = Some(format!("invalid bbo on {ov_venue_id}:{symbol}"));
                tokio::time::sleep(Duration::from_millis(200)).await;
                continue;
            }
            let (side, raw_px) = if qty > 0.0 {
                (Side::Sell, ref_px * 0.985)
            } else {
                (Side::Buy, ref_px * 1.015)
            };
            let limit_px = if spec.venue.is_hyperliquid() {
                quantize_hl_price(raw_px, spec.size_decimals)
            } else {
                round_to_tick(raw_px, spec.tick_size)
            };
            let clean_qty = round_to_step(qty.abs(), spec.qty_step);
            if clean_qty < spec.min_qty {
                return OverlayFlattenOutcome {
                    confirmed_flat: true,
                    last_known_qty: Some(0.0),
                    error: None,
                };
            }
            let cloid = self.oms.next_cloid(ov_venue_id, grid_id, 995);
            let out = ov_venue
                .place_limit(PlaceLimitReq {
                    symbol: symbol.to_string(),
                    side,
                    price: limit_px,
                    qty: clean_qty,
                    policy: OrderPolicy::Gtc,
                    reduce_only: true,
                    is_ioc: true,
                    client_order_id: cloid,
                })
                .await;
            info!(
                "[{grid_id}] overlay flatten attempt {attempt} ({reason}) on {ov_venue_id}:{symbol}: {} {} @ {:.4} -> accepted={} filled={}",
                side, clean_qty, limit_px, out.accepted, out.filled_qty
            );
            let submit_err = if !out.accepted {
                Some(
                    out.error
                        .clone()
                        .unwrap_or_else(|| "overlay flatten IOC rejected".into()),
                )
            } else {
                None
            };
            tokio::time::sleep(Duration::from_millis(200)).await;
            match ov_venue.fetch_account_snapshot().await {
                Ok(after_acct) => {
                    self.accounts.write().insert(ov_venue_id, after_acct.clone());
                    let new_qty = after_acct
                        .positions
                        .get(symbol)
                        .map(|p| p.qty)
                        .unwrap_or(0.0);
                    last_known_qty = Some(new_qty);
                    let closed_abs = (qty.abs() - new_qty.abs()).max(0.0);
                    if closed_abs > 1e-12 {
                        let fill_px = out.avg_px.unwrap_or(ref_px);
                        let rpnl = if entry_px > 0.0 {
                            if qty > 0.0 {
                                (fill_px - entry_px) * closed_abs
                            } else {
                                (entry_px - fill_px) * closed_abs
                            }
                        } else {
                            0.0
                        };
                        let fee = closed_abs * fill_px * (spec.taker_fee_bps.max(0.0) / 10_000.0);
                        if let Some(st) = self.grids.write().get_mut(grid_id) {
                            st.record.overlay_state.live_realized_pnl_usd += rpnl;
                            st.record.overlay_state.live_fees_usd += fee;
                            st.record.overlay_state.live_trades += 1;
                            st.record.overlay_state.live_qty = new_qty;
                            st.record.overlay_state.live_notional_usd = new_qty * ref_px;
                            st.record.overlay_state.last_live_exec_ts = now_ms();
                        }
                    }
                    if new_qty.abs() < spec.min_qty {
                        let msg = format!(
                            "[实盘机动合约平仓] {ov_venue_id} {symbol} 已平清 (原因: {reason})"
                        );
                        self.store.log_event(
                            Some(grid_id),
                            "info",
                            "overlay_live_flatten",
                            &msg,
                            None,
                        );
                        return OverlayFlattenOutcome {
                            confirmed_flat: true,
                            last_known_qty: Some(0.0),
                            error: None,
                        };
                    } else {
                        last_err = Some(submit_err.unwrap_or_else(|| {
                            format!(
                                "residual position remains on {ov_venue_id}:{symbol}: {new_qty:+.6}"
                            )
                        }));
                    }
                }
                Err(e) => {
                    last_err = Some(match submit_err {
                        Some(se) => format!("{se}; post-flatten account verify failed: {e}"),
                        None => format!("post-flatten account verify failed: {e}"),
                    });
                }
            }
        }
        OverlayFlattenOutcome {
            confirmed_flat: false,
            last_known_qty,
            error: Some(last_err.unwrap_or_else(|| "overlay flatten attempts exhausted".into())),
        }
    }

    async fn evaluate_grid_overlay(
        &self,
        grid_id: &str,
        cfg: &GridConfig,
        levels: &[f64],
        unit_qty: f64,
        exchange_pos: f64,
        mark: f64,
    ) {
        // If an earlier live overlay leg failed to confirm flat, keep retrying it and PAUSE any new leg!
        let has_pending = self
            .grids
            .read()
            .get(grid_id)
            .map(|st| st.record.overlay_state.has_pending_flatten())
            .unwrap_or(false);
        if has_pending && !self.retry_pending_overlay_flatten_for_grid(grid_id).await {
            return;
        }
        if cfg.overlay.mode == OverlayMode::Off {
            return;
        }
        let Some(ov_venue) = cfg.overlay.venue else {
            return;
        };
        if mark <= 0.0 || !mark.is_finite() {
            return;
        }

        let resolved_sym = self.resolve_overlay_symbol(
            ov_venue,
            &cfg.symbol,
            cfg.overlay.symbol.as_deref(),
        );
        let has_creds = self
            .venues
            .get(&ov_venue)
            .map(|v| v.has_credentials())
            .unwrap_or(false);
        let grid_funding_apr = self
            .lookup_funding_apr(cfg.venue, &cfg.symbol)
            .unwrap_or(0.0);
        let overlay_funding_apr = self
            .lookup_funding_apr(ov_venue, &resolved_sym)
            .unwrap_or(grid_funding_apr);
        let metrics = self
            .regimes
            .read()
            .get(&(cfg.venue, cfg.symbol.clone()))
            .cloned()
            .unwrap_or_default();

        let avg_px = if !levels.is_empty() {
            levels.iter().sum::<f64>() / (levels.len() as f64)
        } else {
            mark
        };
        let dir_mult = if cfg.direction == GridDirection::Neutral {
            0.65
        } else {
            1.0
        };
        let max_notional =
            (unit_qty * (cfg.grid_count as f64) * avg_px * dir_mult).max(cfg.total_margin_usd * dir_mult);
        let now = now_ms();

        // ---------------------------------------------------------------------
        // Branch A: Shadow Mode (pure deterministic simulation, zero live orders)
        // ---------------------------------------------------------------------
        if cfg.overlay.mode == OverlayMode::Shadow {
            let conflict =
                self.check_overlay_conflict(grid_id, cfg, ov_venue, &resolved_sym, false);
            let (outcome, updated_rec, should_persist) = {
                let mut guard = self.grids.write();
                let Some(st) = guard.get_mut(grid_id) else {
                    return;
                };
                let dt_hours = if st.record.overlay_state.last_funding_ts > 0
                    && now > st.record.overlay_state.last_funding_ts
                {
                    ((now - st.record.overlay_state.last_funding_ts) as f64 / 3_600_000.0)
                        .clamp(0.0, 24.0)
                } else {
                    0.0
                };
                let prev_persist_ts = st.record.overlay_state.last_eval_ts;
                st.record.overlay_state.overlay_venue_has_creds = has_creds;
                st.record.overlay_state.resolved_symbol = Some(resolved_sym.clone());

                let realized = st.record.realized_pnl_usd;
                let out = evaluate_overlay_step(
                    &OverlayEvalInput {
                        cfg,
                        max_grid_notional_usd: max_notional,
                        grid_pos_qty: exchange_pos,
                        grid_realized_pnl_usd: realized,
                        mark_px: mark,
                        bar_high: mark,
                        bar_low: mark,
                        metrics: &metrics,
                        grid_funding_apr_pct: grid_funding_apr,
                        overlay_funding_apr_pct: overlay_funding_apr,
                        dt_hours,
                        exec_cost_rate: 0.00025,
                        now_ts_ms: now,
                        conflict_reason: conflict.clone(),
                        current_live_qty: None,
                    },
                    &mut st.record.overlay_state,
                );
                let periodic_save = prev_persist_ts == 0 || (now - prev_persist_ts) >= 300_000;
                let persist = out.changed || periodic_save;
                if persist {
                    st.record.updated_ts = now;
                }
                (out, st.record.clone(), persist)
            };

            if should_persist {
                let _ = self.store.upsert_grid(&updated_rec);
            }

            if let Some(summary) = outcome.action_summary {
                let ov_st = &updated_rec.overlay_state;
                let severity = match ov_st.phase {
                    OverlayPhase::ConflictBlocked | OverlayPhase::ProtectiveHedge => "warn",
                    _ => "info",
                };
                self.store.log_event(
                    Some(grid_id),
                    severity,
                    "overlay_signal",
                    &summary,
                    Some(&json!({
                        "mode": "shadow",
                        "overlay_venue": ov_venue.as_str(),
                        "overlay_symbol": resolved_sym,
                        "phase": ov_st.phase.as_str(),
                        "target_notional_usd": ov_st.target_notional_usd,
                        "shadow_notional_usd": ov_st.shadow_notional_usd,
                        "shadow_net_pnl_usd": ov_st.shadow_net_pnl_usd(),
                        "inv_ratio": ov_st.inv_ratio,
                        "funding_spread_apr_pct": ov_st.funding_spread_apr_pct,
                        "conflict": ov_st.conflict_reason,
                    })),
                );
                let creds_note = if has_creds {
                    "独立账号已连接"
                } else {
                    "仅影子观察（未配实盘密钥）"
                };
                let body = format!(
                    "{summary}\n主网格: {} {} | 机动腿: {} {} ({creds_note})\n影子累计净盈亏: ${:+.2} (已实现 ${:+.2} · 浮盈 ${:+.2} · 资金费 ${:+.2} · 调仓 {} 次)",
                    cfg.venue,
                    cfg.symbol,
                    ov_venue,
                    resolved_sym,
                    ov_st.shadow_net_pnl_usd(),
                    ov_st.shadow_realized_pnl_usd,
                    ov_st.shadow_unrealized_pnl_usd,
                    ov_st.shadow_funding_usd,
                    ov_st.shadow_trades
                );
                self.alerter.notify(
                    &format!("overlay:{grid_id}:{}", ov_st.phase.as_str()),
                    severity,
                    &format!("方案一机动合约 · {} ({})", cfg.symbol, ov_st.phase.label_zh()),
                    &body,
                );
            }
            return;
        }

        // ---------------------------------------------------------------------
        // Branch B: LIVE Mode (real cross-venue execution with strict safety guards!)
        // ---------------------------------------------------------------------
        let Some(ov_venue_impl) = self.venues.get(&ov_venue).cloned() else {
            return;
        };
        if !ov_venue_impl.has_credentials() {
            if let Some(st) = self.grids.write().get_mut(grid_id) {
                st.record.overlay_state.overlay_venue_has_creds = false;
                st.record.overlay_state.last_exec_error =
                    Some(format!("{ov_venue} 缺少实盘密钥，跳过 Live 执行"));
            }
            return;
        }

        // 1. Fetch live exchange truth on target overlay venue
        let ov_acct = match ov_venue_impl.fetch_account_snapshot().await {
            Ok(a) => {
                self.accounts.write().insert(ov_venue, a.clone());
                a
            }
            Err(e) => {
                warn!("[{grid_id}] overlay live fetch_account_snapshot on {ov_venue} failed: {e}");
                if let Some(st) = self.grids.write().get_mut(grid_id) {
                    st.record.overlay_state.last_exec_error =
                        Some(format!("读取 {ov_venue} 账户失败: {e}"));
                }
                return;
            }
        };
        let ov_bbo = match ov_venue_impl.fetch_bbo(&resolved_sym).await {
            Ok(b) if b.is_valid() => b,
            _ => self
                .bbos
                .read()
                .get(&(ov_venue, resolved_sym.clone()))
                .copied()
                .unwrap_or_default(),
        };
        let ov_mark = ov_bbo.reference_price();
        if ov_mark <= 0.0 || !ov_mark.is_finite() {
            if let Some(st) = self.grids.write().get_mut(grid_id) {
                st.record.overlay_state.last_exec_error =
                    Some(format!("无法获取 {ov_venue} {resolved_sym} 有效行情"));
            }
            return;
        }
        let ov_spec = self.get_or_fallback_spec(ov_venue, &resolved_sym);
        let ov_pos_snap = ov_acct.positions.get(&resolved_sym).cloned();
        let raw_actual_qty = ov_pos_snap.as_ref().map(|p| p.qty).unwrap_or(0.0);
        let actual_qty = if raw_actual_qty.abs() < ov_spec.min_qty * 0.5 {
            0.0
        } else {
            raw_actual_qty
        };
        let actual_entry = ov_pos_snap.as_ref().map(|p| p.entry_price).unwrap_or(0.0);
        let actual_upnl = ov_pos_snap
            .as_ref()
            .map(|p| {
                if p.unrealized_pnl.abs() > 1e-9 || p.entry_price <= 0.0 {
                    p.unrealized_pnl
                } else {
                    (ov_mark - p.entry_price) * p.qty
                }
            })
            .unwrap_or(0.0);
        let actual_liq = ov_pos_snap.as_ref().and_then(|p| p.liquidation_price);

        // Determine whether this grid already owns the live overlay leg (survives restarts via SQLite!)
        let prev_live_owned = {
            let g = self.grids.read();
            g.get(grid_id)
                .map(|st| {
                    st.record.overlay_state.live_adopted
                        || st.record.overlay_state.live_qty.abs() >= ov_spec.min_qty * 0.5
                })
                .unwrap_or(false)
        };
        let is_live_owned = prev_live_owned && actual_qty.abs() >= ov_spec.min_qty * 0.5;

        // 2. Multi-source conflict guard (permits our own owned live position, blocks foreign ones!)
        let conflict = self.check_overlay_conflict(
            grid_id,
            cfg,
            ov_venue,
            &resolved_sym,
            is_live_owned,
        );

        // 3. Evaluate pure Scheme 1 step against real exchange `actual_qty`
        let ov_budget = cfg.overlay.effective_margin_budget(cfg.total_margin_usd);
        let ov_lev = cfg
            .overlay
            .leverage
            .clamp(1, ov_spec.max_leverage.min(10).max(1));
        let isolated_notional_cap = (ov_budget * (ov_lev as f64) * 0.90).max(ov_spec.min_notional);

        let budget_stopout = is_live_owned
            && actual_qty.abs() >= ov_spec.min_qty
            && actual_upnl <= -(ov_budget * 0.85);
        let liq_danger = is_live_owned
            && actual_qty.abs() >= ov_spec.min_qty
            && actual_liq
                .map(|liq| liq > 0.0 && ((ov_mark - liq).abs() / ov_mark) * 100.0 < cfg.min_liq_distance_pct)
                .unwrap_or(false);

        let (outcome, last_exec_ts, updated_rec_pre, should_persist_pre) = {
            let mut guard = self.grids.write();
            let Some(st) = guard.get_mut(grid_id) else {
                return;
            };
            let prev_persist_ts = st.record.overlay_state.last_eval_ts;
            st.record.overlay_state.overlay_venue_has_creds = has_creds;
            st.record.overlay_state.resolved_symbol = Some(resolved_sym.clone());
            // Sync ground-truth live exchange metrics before evaluating
            if actual_qty.abs() < ov_spec.min_qty * 0.5 {
                st.record.overlay_state.live_qty = 0.0;
                st.record.overlay_state.live_avg_entry = 0.0;
                st.record.overlay_state.live_notional_usd = 0.0;
                st.record.overlay_state.live_unrealized_pnl_usd = 0.0;
                st.record.overlay_state.live_liq_price = None;
                st.record.overlay_state.live_adopted = false;
            } else if is_live_owned {
                st.record.overlay_state.live_qty = actual_qty;
                st.record.overlay_state.live_avg_entry = actual_entry;
                st.record.overlay_state.live_notional_usd = actual_qty * ov_mark;
                st.record.overlay_state.live_unrealized_pnl_usd = actual_upnl;
                st.record.overlay_state.live_liq_price = actual_liq;
            }

            let realized = st.record.realized_pnl_usd;
            let out = evaluate_overlay_step(
                &OverlayEvalInput {
                    cfg,
                    max_grid_notional_usd: max_notional,
                    grid_pos_qty: exchange_pos,
                    grid_realized_pnl_usd: realized,
                    mark_px: mark,
                    bar_high: mark,
                    bar_low: mark,
                    metrics: &metrics,
                    grid_funding_apr_pct: grid_funding_apr,
                    overlay_funding_apr_pct: overlay_funding_apr,
                    dt_hours: 0.0,
                    exec_cost_rate: ov_spec.taker_fee_bps.max(0.0) / 10_000.0,
                    now_ts_ms: now,
                    conflict_reason: conflict.clone(),
                    current_live_qty: Some(if is_live_owned { actual_qty } else { 0.0 }),
                },
                &mut st.record.overlay_state,
            );

            // Clamp displayed & executable target notional to isolated margin budget * leverage * 0.90
            let capped_target = if budget_stopout || liq_danger {
                0.0
            } else {
                st.record
                    .overlay_state
                    .target_notional_usd
                    .clamp(-isolated_notional_cap, isolated_notional_cap)
            };
            st.record.overlay_state.target_notional_usd = capped_target;
            if budget_stopout {
                st.record.overlay_state.last_reason = format!(
                    "触发隔离预算止损 (浮亏 ${:.2} <= -85% 预算 ${:.1})，强制平仓保护",
                    actual_upnl, ov_budget
                );
            } else if liq_danger {
                st.record.overlay_state.last_reason = format!(
                    "触发机动腿强平距离保护 (< {:.1}%)，强制平仓",
                    cfg.min_liq_distance_pct
                );
            }

            let periodic_save = prev_persist_ts == 0 || (now - prev_persist_ts) >= 300_000;
            let persist = out.changed || budget_stopout || liq_danger || periodic_save;
            if persist {
                st.record.updated_ts = now;
            }
            (
                out,
                st.record.overlay_state.last_live_exec_ts,
                st.record.clone(),
                persist,
            )
        };

        if should_persist_pre {
            let _ = self.store.upsert_grid(&updated_rec_pre);
        }

        // Notify conflict immediately if blocked
        if conflict.is_some() {
            if let Some(summary) = outcome.action_summary {
                self.store.log_event(
                    Some(grid_id),
                    "warn",
                    "overlay_signal",
                    &summary,
                    Some(&json!({
                        "mode": "live",
                        "overlay_venue": ov_venue.as_str(),
                        "overlay_symbol": resolved_sym,
                        "phase": "CONFLICT_BLOCKED",
                        "conflict": conflict,
                    })),
                );
                self.alerter.notify(
                    &format!("overlay:{grid_id}:CONFLICT_BLOCKED"),
                    "warn",
                    &format!("方案一实盘机动合约 · {} (冲突拦截)", cfg.symbol),
                    &summary,
                );
            }
            return;
        }

        // 4. Determine whether a real order must be executed now
        let mut target_ntl = updated_rec_pre.overlay_state.target_notional_usd;
        let cur_live_qty = if is_live_owned { actual_qty } else { 0.0 };
        let cur_live_ntl = cur_live_qty * ov_mark;
        let emergency_exit = budget_stopout || liq_danger;
        let full_unwind_needed =
            target_ntl.abs() < 1e-6 && cur_live_qty.abs() >= ov_spec.min_qty;
        let urgent = emergency_exit || outcome.live_urgent || full_unwind_needed;

        let mut need_exec = emergency_exit || full_unwind_needed || outcome.live_rebalance_needed;
        if need_exec && !full_unwind_needed && !emergency_exit {
            // Re-check against capped target so hitting isolated_notional_cap never causes tiny churn!
            let capped_delta_ntl = (target_ntl - cur_live_ntl).abs();
            let min_rebal_ntl = (ov_spec.min_notional * 1.15).max(8.0);
            if capped_delta_ntl < min_rebal_ntl {
                need_exec = false;
            }
        }
        if !need_exec {
            return;
        }

        if !self.limits.live_trading {
            info!(
                "[{grid_id}] [DRY-RUN] overlay live intent on {ov_venue}:{resolved_sym}: cur=${:+.1} -> target=${:+.1}",
                cur_live_ntl, target_ntl
            );
            return;
        }

        // Cooldown guard for non-urgent rebalances
        let cooldown_ms = (cfg.overlay.rebalance_cooldown_secs as i64) * 1000;
        if !urgent && last_exec_ts > 0 && (now - last_exec_ts) < cooldown_ms {
            return;
        }

        // 5. Venue-level Free Margin & Cumulative Isolated Budget Guard for risk-increasing trades
        //    (risk-reducing trades & emergency exits are ALWAYS allowed!)
        let increasing_risk =
            !emergency_exit && target_ntl.abs() > cur_live_ntl.abs() && cur_live_ntl * target_ntl >= 0.0;
        if increasing_risk {
            let cum_live_net = updated_rec_pre.overlay_state.live_net_pnl_usd();
            if cum_live_net <= -(ov_budget * 0.85) {
                let err = format!(
                    "机动腿累计净亏 ${:.2} 已触及隔离预算 ${:.1} 的 85% 熔断上限，暂停新开仓（调高预算后可恢复）",
                    cum_live_net, ov_budget
                );
                if let Some(st) = self.grids.write().get_mut(grid_id) {
                    st.record.overlay_state.last_exec_error = Some(err.clone());
                    st.record.updated_ts = now;
                }
                self.alerter.notify(
                    &format!("overlay:{grid_id}:budget_halted"),
                    "warn",
                    &format!("方案一实盘机动合约 · {} (隔离预算熔断)", cfg.symbol),
                    &err,
                );
                return;
            }
            let free_ratio = if ov_acct.equity_usd > 1.0 {
                ov_acct.free_margin_usd / ov_acct.equity_usd
            } else {
                0.0
            };
            let min_free_ratio = self.limits.min_venue_free_margin_ratio;
            if ov_acct.free_margin_usd < cfg.min_free_margin_usd || free_ratio < min_free_ratio {
                let err = format!(
                    "{ov_venue} 可用保证金不足 (${:.1} / {:.0}% < 下限 {:.0}%)，暂停机动腿加仓",
                    ov_acct.free_margin_usd,
                    free_ratio * 100.0,
                    min_free_ratio * 100.0
                );
                if let Some(st) = self.grids.write().get_mut(grid_id) {
                    st.record.overlay_state.last_exec_error = Some(err.clone());
                    st.record.updated_ts = now;
                }
                self.alerter.notify(
                    &format!("overlay:{grid_id}:low_margin"),
                    "warn",
                    &format!("方案一实盘机动合约 · {} (保证金不足)", cfg.symbol),
                    &err,
                );
                return;
            }
            let max_safe_add_ntl = (ov_acct.free_margin_usd - cfg.min_free_margin_usd * 0.5)
                .max(0.0)
                * 0.75
                * (ov_lev as f64);
            let add_ntl = target_ntl.abs() - cur_live_ntl.abs();
            if add_ntl > max_safe_add_ntl {
                let scaled_abs = cur_live_ntl.abs() + max_safe_add_ntl;
                if scaled_abs - cur_live_ntl.abs() < ov_spec.min_notional {
                    let err = format!(
                        "{ov_venue} 可用保证金仅支持追加 ${:.1} (< 最小名义 ${:.1})，跳过本次加仓",
                        max_safe_add_ntl, ov_spec.min_notional
                    );
                    if let Some(st) = self.grids.write().get_mut(grid_id) {
                        st.record.overlay_state.last_exec_error = Some(err);
                    }
                    return;
                }
                target_ntl = target_ntl.signum() * scaled_abs;
            }
        }

        // 6. Compute exact IOC order parameters (Two-step close-first on direction flips!)
        let target_qty = target_ntl / ov_mark;
        let (side, order_qty, reduce_only, step_desc) =
            if cur_live_qty.abs() >= ov_spec.min_qty && cur_live_qty * target_qty < 0.0 {
                // Direction flip: step 1 closes existing leg cleanly with reduce_only=true
                let s = if cur_live_qty > 0.0 {
                    Side::Sell
                } else {
                    Side::Buy
                };
                (
                    s,
                    floor_to_step(cur_live_qty.abs(), ov_spec.qty_step),
                    true,
                    "翻向先平旧腿",
                )
            } else if target_qty.abs() < ov_spec.min_qty * 0.5 {
                let s = if cur_live_qty > 0.0 {
                    Side::Sell
                } else {
                    Side::Buy
                };
                (
                    s,
                    floor_to_step(cur_live_qty.abs(), ov_spec.qty_step),
                    true,
                    if emergency_exit {
                        "风控强平"
                    } else {
                        "平仓归零"
                    },
                )
            } else {
                let delta_qty = target_qty - cur_live_qty;
                let s = if delta_qty > 0.0 {
                    Side::Buy
                } else {
                    Side::Sell
                };
                let is_reduce = cur_live_qty.abs() >= ov_spec.min_qty && cur_live_qty * delta_qty < 0.0;
                let q = if is_reduce {
                    floor_to_step(delta_qty.abs().min(cur_live_qty.abs()), ov_spec.qty_step)
                } else {
                    floor_to_step(delta_qty.abs(), ov_spec.qty_step)
                };
                (s, q, is_reduce, if is_reduce { "减仓" } else { "开仓/加仓" })
            };

        if order_qty < ov_spec.min_qty {
            return;
        }
        if !reduce_only && order_qty * ov_mark < ov_spec.min_notional {
            return;
        }

        // CAS lock so overlapping reconciles can never double-fire an overlay order
        let oms_key = format!("ov:{grid_id}");
        if !self.oms.try_claim_place(&oms_key, 0, side) {
            return;
        }

        // Best-effort set isolated/overlay leverage before fresh open
        if !reduce_only && cur_live_qty.abs() < ov_spec.min_qty * 0.5 {
            let _ = ov_venue_impl.set_leverage(&resolved_sym, ov_lev).await;
        }

        // Slippage-capped IOC limit price
        let slip = if emergency_exit {
            0.015 // 150 bps cap for emergency stop-out
        } else {
            cfg.overlay.max_slippage_bps.clamp(5.0, 200.0) / 10_000.0
        };
        let raw_px = match side {
            Side::Buy => (if ov_bbo.ask > 0.0 { ov_bbo.ask } else { ov_mark }) * (1.0 + slip),
            Side::Sell => (if ov_bbo.bid > 0.0 { ov_bbo.bid } else { ov_mark }) * (1.0 - slip),
        };
        let limit_px = if ov_spec.venue.is_hyperliquid() {
            quantize_hl_price(raw_px, ov_spec.size_decimals)
        } else {
            round_to_tick(raw_px, ov_spec.tick_size)
        };
        let cloid = self.oms.next_cloid(ov_venue, grid_id, 996);

        let submit = ov_venue_impl
            .place_limit(PlaceLimitReq {
                symbol: resolved_sym.clone(),
                side,
                price: limit_px,
                qty: order_qty,
                policy: OrderPolicy::Gtc,
                reduce_only,
                is_ioc: true,
                client_order_id: cloid,
            })
            .await;
        self.oms.release_place(&oms_key, 0, side);

        // 7. Post-trade truth verification & exact PnL/fee/adoption persistence
        if ov_venue != VenueId::Sim {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let post_acct = ov_venue_impl.fetch_account_snapshot().await.ok();
        if let Some(ref pa) = post_acct {
            self.accounts.write().insert(ov_venue, pa.clone());
        }
        let post_pos = post_acct
            .as_ref()
            .and_then(|a| a.positions.get(&resolved_sym))
            .cloned();
        let new_qty = post_pos
            .as_ref()
            .map(|p| {
                if p.qty.abs() < ov_spec.min_qty * 0.5 {
                    0.0
                } else {
                    p.qty
                }
            })
            .unwrap_or(if submit.accepted && submit.filled_qty > 0.0 {
                cur_live_qty + if side == Side::Buy { submit.filled_qty } else { -submit.filled_qty }
            } else {
                cur_live_qty
            });
        let filled_signed = new_qty - cur_live_qty;
        let fill_px = submit.avg_px.unwrap_or(ov_mark);

        let (final_rec, exec_msg) = {
            let mut guard = self.grids.write();
            let Some(st) = guard.get_mut(grid_id) else {
                return;
            };
            let ov_st = &mut st.record.overlay_state;
            if filled_signed.abs() > 1e-12 {
                // Realized PnL when reducing or closing
                if cur_live_qty.abs() > 1e-12
                    && cur_live_qty * filled_signed < 0.0
                    && actual_entry > 0.0
                {
                    let closed_abs = cur_live_qty.abs().min(filled_signed.abs());
                    let rpnl = if cur_live_qty > 0.0 {
                        (fill_px - actual_entry) * closed_abs
                    } else {
                        (actual_entry - fill_px) * closed_abs
                    };
                    ov_st.live_realized_pnl_usd += rpnl;
                }
                let fee_usd =
                    filled_signed.abs() * fill_px * (ov_spec.taker_fee_bps.max(0.0) / 10_000.0);
                ov_st.live_fees_usd += fee_usd;
                ov_st.live_trades += 1;
                ov_st.last_live_exec_ts = now_ms();
                ov_st.last_exec_error = None;
                ov_st.live_qty = new_qty;
                ov_st.live_adopted = new_qty.abs() >= ov_spec.min_qty * 0.5;
                if ov_st.live_adopted {
                    ov_st.live_avg_entry = post_pos
                        .as_ref()
                        .map(|p| p.entry_price)
                        .filter(|&e| e > 0.0)
                        .unwrap_or(fill_px);
                    ov_st.live_notional_usd = new_qty * ov_mark;
                    ov_st.live_unrealized_pnl_usd = post_pos
                        .as_ref()
                        .map(|p| p.unrealized_pnl)
                        .unwrap_or(0.0);
                    ov_st.live_liq_price = post_pos.as_ref().and_then(|p| p.liquidation_price);
                    ov_st.phase = if outcome.desired_phase == OverlayPhase::IdleDeadzone {
                        OverlayPhase::ProtectiveHedge
                    } else {
                        outcome.desired_phase
                    };
                } else {
                    ov_st.live_avg_entry = 0.0;
                    ov_st.live_notional_usd = 0.0;
                    ov_st.live_unrealized_pnl_usd = 0.0;
                    ov_st.live_liq_price = None;
                    ov_st.phase = OverlayPhase::IdleDeadzone;
                }
                st.record.updated_ts = now_ms();
                let summary = format!(
                    "[实盘执行·{step_desc}] {ov_venue} {resolved_sym} {} {:.6} @ {:.4} | 实盘持仓 ${:+.1} (目标 ${:+.1}) | {}",
                    side,
                    filled_signed.abs(),
                    fill_px,
                    ov_st.live_notional_usd,
                    target_ntl,
                    ov_st.last_reason
                );
                (st.record.clone(), Some(summary))
            } else {
                let err_txt = submit
                    .error
                    .clone()
                    .unwrap_or_else(|| "ioc_unfilled_within_slippage_cap".into());
                ov_st.last_exec_error = Some(format!("{step_desc}未成交: {err_txt}"));
                st.record.updated_ts = now_ms();
                (st.record.clone(), None)
            }
        };

        let _ = self.store.upsert_grid(&final_rec);

        if let Some(msg) = exec_msg {
            let ov_st = &final_rec.overlay_state;
            let severity = if emergency_exit || ov_st.phase == OverlayPhase::ProtectiveHedge {
                "warn"
            } else {
                "info"
            };
            self.store.log_event(
                Some(grid_id),
                severity,
                "overlay_live_exec",
                &msg,
                Some(&json!({
                    "mode": "live",
                    "step": step_desc,
                    "overlay_venue": ov_venue.as_str(),
                    "overlay_symbol": resolved_sym,
                    "side": side.as_str(),
                    "filled_qty": filled_signed.abs(),
                    "fill_px": fill_px,
                    "reduce_only": reduce_only,
                    "live_qty": ov_st.live_qty,
                    "live_notional_usd": ov_st.live_notional_usd,
                    "target_notional_usd": ov_st.target_notional_usd,
                    "live_net_pnl_usd": ov_st.live_net_pnl_usd(),
                    "phase": ov_st.phase.as_str(),
                })),
            );
            let body = format!(
                "{msg}\n主网格: {} {} | 机动腿: {} {} ({ov_lev}x · 预算 ${:.1})\n实盘累计净盈亏: ${:+.2} (已实现 ${:+.2} · 浮盈 ${:+.2} · 资金费 ${:+.2} · 费 -${:.2} · 成交 {} 次)",
                cfg.venue,
                cfg.symbol,
                ov_venue,
                resolved_sym,
                ov_budget,
                ov_st.live_net_pnl_usd(),
                ov_st.live_realized_pnl_usd,
                ov_st.live_unrealized_pnl_usd,
                ov_st.live_funding_usd,
                ov_st.live_fees_usd,
                ov_st.live_trades
            );
            self.alerter.notify(
                &format!("overlay:{grid_id}:live:{}", ov_st.phase.as_str()),
                severity,
                &format!("方案一实盘机动合约 · {} ({})", cfg.symbol, ov_st.phase.label_zh()),
                &body,
            );
        } else if let Some(ref err) = final_rec.overlay_state.last_exec_error {
            warn!("[{grid_id}] overlay live order did not fill on {ov_venue}:{resolved_sym}: {err}");
            self.store.log_event(
                Some(grid_id),
                "warn",
                "overlay_live_error",
                err,
                None,
            );
        }
    }

    pub async fn test_alert(&self) -> Result<String> {
        let grids = self.grids.read().len();
        let summary = format!(
            "mode={} active_grids={} uptime={}s",
            if self.limits.live_trading { "LIVE" } else { "DRY-RUN" },
            grids,
            ((now_ms() - self.started_ts) / 1000).max(0)
        );
        self.alerter.send_test(&summary).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alerts::AlertConfig;
    use grid_core::{GridSpacing, OrderPolicy};
    use grid_venues::sim::SimVenue;
    use parking_lot::RwLock;

    fn make_sim_engine(store: Arc<GridStore>) -> (Arc<GridEngine>, Arc<SimVenue>) {
        let specs: SharedSpecs = Arc::new(RwLock::new(HashMap::new()));
        let bbos: SharedBbos = Arc::new(RwLock::new(HashMap::new()));
        let sim = Arc::new(SimVenue::new(specs.clone(), bbos.clone(), 1000.0));
        let mut venues: HashMap<VenueId, Arc<dyn GridVenue>> = HashMap::new();
        venues.insert(VenueId::Sim, sim.clone());
        let limits = EngineLimits {
            live_trading: true,
            max_grid_margin_usd: 5000.0,
            max_total_margin_usd: 10000.0,
            reconcile_interval_secs: 5,
            accounting_interval_secs: 60,
            degraded_alert_after_secs: 300,
            max_venue_twe: 4.0,
            min_venue_free_margin_ratio: 0.20,
        };
        let alerter = Arc::new(Alerter::new(AlertConfig::default()));
        let eng = GridEngine::new(limits, venues, specs, bbos, store, alerter);
        (eng, sim)
    }

    fn base_cfg() -> GridConfig {
        GridConfig {
            id: "g-hype01".into(),
            name: "HYPE Adopt Test".into(),
            venue: VenueId::Sim,
            symbol: "HYPE-USD".into(),
            direction: GridDirection::Long,
            spacing: GridSpacing::Arithmetic,
            lower_price: 73.0,
            upper_price: 82.0,
            grid_count: 20,
            total_margin_usd: 450.0,
            margin_buffer_pct: 12.0,
            leverage: 10,
            qty_per_grid: Some(1.01536243),
            policy: OrderPolicy::PostOnly,
            stop_mode: StopMode::None,
            stop_lower_price: None,
            stop_upper_price: None,
            soft_stop_confirm_secs: 0,
            out_of_range: OutOfRangeMode::Hold,
            trailing_step_limit: None,
            min_free_margin_usd: 20.0,
            min_liq_distance_pct: 10.0,
            drift_policy: DriftPolicy::Adopt,
            adopt_existing_position: true,
            max_active_orders_per_side: None,
            ..GridConfig::default()
        }
    }

    #[tokio::test]
    async fn test_end_to_end_adoption_degraded_self_heal_and_restart_takeover() {
        let store = Arc::new(GridStore::open_in_memory().unwrap());
        let (eng, sim) = make_sim_engine(store.clone());
        eng.init().await.unwrap();

        // Simulate existing stuck Bulk position: 5.07681214 HYPE long while price is underwater at 69.05!
        sim.set_position("HYPE-USD", 5.07681214, 73.72);
        sim.step_price("HYPE-USD", 69.05);

        let rec = eng
            .create_grid(CreateGridRequest {
                config: base_cfg(),
                auto_start: true,
            })
            .await
            .unwrap();
        // Automatically enters HOLDING_ONLY with 5 TP sells resting above!
        assert_eq!(rec.status, GridStatus::HoldingOnly);
        let open = sim.fetch_open_orders(Some("HYPE-USD")).await.unwrap();
        assert_eq!(open.len(), 5);
        assert!(open.iter().all(|o| o.side == Side::Sell && o.reduce_only));

        // Simulate transient API failure -> enters DEGRADED without canceling ANY resting TP sell orders!
        sim.set_fail_reads(true);
        eng.reconcile_grid("g-hype01").await;
        assert_eq!(
            eng.get_grid_view("g-hype01").unwrap().record.status,
            GridStatus::Degraded
        );
        sim.set_fail_reads(false);
        assert_eq!(sim.fetch_open_orders(Some("HYPE-USD")).await.unwrap().len(), 5);

        // Price recovers into range (73.60) -> triggers 73.45 TP sell fill AND self-heals to RUNNING!
        let fills = sim.step_price("HYPE-USD", 73.60);
        assert_eq!(fills.len(), 1);
        for f in fills {
            eng.on_fill(f).await;
        }
        eng.reconcile_grid("g-hype01").await;
        let view = eng.get_grid_view("g-hype01").unwrap();
        assert_eq!(view.record.status, GridStatus::Running);
        assert_eq!(view.record.completed_cycles, 1);

        // Simulate FULL PROCESS RESTART (new engine reading same SQLite store, same live exchange):
        let orders_before = sim.fetch_open_orders(Some("HYPE-USD")).await.unwrap();
        let (eng2, _sim_unused) = {
            let specs = eng.specs().clone();
            let bbos = eng.bbos().clone();
            let mut venues: HashMap<VenueId, Arc<dyn GridVenue>> = HashMap::new();
            venues.insert(VenueId::Sim, sim.clone());
            let alerter = Arc::new(Alerter::new(AlertConfig::default()));
            (
                GridEngine::new(eng.limits.clone(), venues, specs, bbos, store.clone(), alerter),
                sim.clone(),
            )
        };
        eng2.init().await.unwrap();
        eng2.reconcile_grid("g-hype01").await;
        let orders_after = sim.fetch_open_orders(Some("HYPE-USD")).await.unwrap();
        // ZERO churn on restart — exact same order IDs seamlessly adopted!
        let ids_before: HashSet<String> = orders_before.into_iter().map(|o| o.order_id).collect();
        let ids_after: HashSet<String> = orders_after.into_iter().map(|o| o.order_id).collect();
        assert_eq!(ids_before, ids_after);
    }

    #[tokio::test]
    async fn test_lifo_v2_startup_rebuild_and_consistent_net_pnl() {
        let store = Arc::new(GridStore::open_in_memory().unwrap());
        let (eng, sim) = make_sim_engine(store.clone());

        // Seed a legacy v0 grid with FIFO-corrupted realized_pnl = -0.8244 (like ZEC drawdown!)
        let mut legacy = GridRecord {
            config: GridConfig {
                id: "g-zec-legacy".into(),
                name: "ZEC Legacy".into(),
                venue: VenueId::Sim,
                symbol: "HYPE-USD".into(),
                direction: GridDirection::Long,
                spacing: GridSpacing::Geometric,
                lower_price: 55.0,
                upper_price: 80.0,
                grid_count: 20,
                total_margin_usd: 200.0,
                leverage: 3,
                qty_per_grid: Some(1.0),
                ..GridConfig::default()
            },
            status: GridStatus::Running,
            status_reason: None,
            effective_qty_per_grid: 1.0,
            trailing_shifts_done: 0,
            realized_pnl_usd: -5.0, // corrupted legacy FIFO number
            grid_profit_usd: -5.0,
            non_grid_realized_pnl_usd: 0.0,
            total_fees_usd: 0.0,
            total_funding_usd: -0.10,
            completed_cycles: 1,
            anchor_level: None,
            open_lots: Vec::new(),
            accounting_version: 0, // legacy!
            unstuck_realized_loss_usd: 0.0,
            overlay_state: OverlayRuntimeState::default(),
            created_ts: 1000,
            updated_ts: 2000,
        };
        store.upsert_grid(&legacy).unwrap();
        // Historical fills:
        // 1) Buy 1 @ 75, Buy 1 @ 70, Buy 1 @ 65 -> Sell 1 @ 68 (Maker grid bounce: +$3!)
        // 2) Taker stop-loss Sell 2 @ 60 (closes 70 and 75 -> -$10 + -$15 = -$25 non-grid!)
        // 3) Buy 1 @ 62, Buy 1 @ 60 -> Sell 1 @ 63 (Maker grid bounce: +$3!) -> net pos = 1 @ 62
        let hist = [
            ("f1", Side::Buy, 75.0, 1.0, 0.01, true, 1001),
            ("f2", Side::Buy, 70.0, 1.0, 0.01, true, 1002),
            ("f3", Side::Buy, 65.0, 1.0, 0.01, true, 1003),
            ("f4", Side::Sell, 68.0, 1.0, 0.01, true, 1004),
            ("f5", Side::Sell, 60.0, 2.0, 0.05, false, 1005), // Taker stop-loss!
            ("f6", Side::Buy, 62.0, 1.0, 0.01, true, 1006),
            ("f7", Side::Buy, 60.0, 1.0, 0.01, true, 1007),
            ("f8", Side::Sell, 63.0, 1.0, 0.01, true, 1008),
        ];
        let mut cashflow = 0.0;
        let mut fees = 0.0;
        for (fid, side, px, qty, fee, mk, ts) in hist {
            store
                .insert_fill(
                    &legacy.config.id,
                    &FillEvent {
                        venue: VenueId::Sim,
                        symbol: "HYPE-USD".into(),
                        fill_id: fid.into(),
                        order_id: fid.into(),
                        client_order_id: None,
                        side,
                        price: px,
                        qty,
                        fee_usd: fee,
                        is_maker: mk,
                        ts_ms: ts,
                    },
                )
                .unwrap();
            cashflow += if side == Side::Sell { px * qty } else { -px * qty };
            fees += fee;
        }
        // Exchange has live pos = 1.0 @ avg entry 61.0 (different from remaining LIFO lot 62.0!), mark = 64.0
        sim.set_position("HYPE-USD", 1.0, 61.0);
        sim.step_price("HYPE-USD", 64.0);
        eng.init().await.unwrap();

        let view = eng.get_grid_view("g-zec-legacy").unwrap();
        legacy = view.record.clone();
        assert_eq!(legacy.accounting_version, ACCOUNTING_VERSION_LIFO_V2);
        // Pure grid profit = +$3 (68-65) + $3 (63-60) = +$6.00 (2 cycles)
        assert!((legacy.grid_profit_usd - 6.0).abs() < 1e-6, "got {}", legacy.grid_profit_usd);
        assert_eq!(legacy.completed_cycles, 2);
        // Non-grid stop-loss = (60-70) + (60-75) = -$25.00
        assert!((legacy.non_grid_realized_pnl_usd - (-25.0)).abs() < 1e-6);
        assert!((legacy.realized_pnl_usd - (-19.0)).abs() < 1e-6);
        // Remaining LIFO lot is 1 @ 62.0 -> lot_upnl at mark 64.0 = +$2.00 (NOT exchange avg-cost +$3.00!)
        assert!((view.unrealized_pnl_usd - 2.0).abs() < 1e-6, "got {}", view.unrealized_pnl_usd);
        // Exact conservation: net_pnl == cashflow + 1.0 * 64.0 + funding (-0.10) - fees!
        let ground_truth = cashflow + 64.0 - 0.10 - fees;
        assert!(
            (view.net_pnl_usd - ground_truth).abs() < 1e-6,
            "net_pnl {} != ground_truth {}",
            view.net_pnl_usd,
            ground_truth
        );
    }

    #[tokio::test]
    async fn test_trailing_up_and_soft_stop() {
        let store = Arc::new(GridStore::open_in_memory().unwrap());
        let (eng, sim) = make_sim_engine(store);
        eng.init().await.unwrap();
        sim.step_price("HYPE-USD", 75.0);

        let mut cfg = base_cfg();
        cfg.id = "g-trail01".into();
        cfg.lower_price = 70.0;
        cfg.upper_price = 80.0;
        cfg.grid_count = 10;
        cfg.qty_per_grid = Some(1.0);
        cfg.out_of_range = OutOfRangeMode::TrailingUp;
        cfg.trailing_step_limit = Some(5);
        cfg.stop_mode = StopMode::SoftStop;
        cfg.stop_lower_price = Some(68.0);
        cfg.soft_stop_confirm_secs = 0;

        eng.create_grid(CreateGridRequest {
            config: cfg,
            auto_start: true,
        })
        .await
        .unwrap();

        // Breakout to 81.8 -> range shifts up by 1 step to [71, 81], stop shifts to 69!
        sim.step_price("HYPE-USD", 81.8);
        eng.reconcile_grid("g-trail01").await;
        let v = eng.get_grid_view("g-trail01").unwrap();
        assert_eq!(v.record.config.lower_price, 71.0);
        assert_eq!(v.record.config.upper_price, 81.0);
        assert_eq!(v.record.config.stop_lower_price, Some(69.0));
        assert_eq!(v.record.trailing_shifts_done, 1);

        // Give it a position, then breach soft_stop (68.5 <= 69.0) -> clean flatten & STOPPED!
        sim.set_position("HYPE-USD", 2.0, 72.0);
        sim.step_price("HYPE-USD", 68.5);
        eng.reconcile_grid("g-trail01").await;
        let v2 = eng.get_grid_view("g-trail01").unwrap();
        assert_eq!(v2.record.status, GridStatus::Stopped);
        let acct = sim.fetch_account_snapshot().await.unwrap();
        assert!(acct.positions.get("HYPE-USD").is_none());
    }

    #[tokio::test]
    async fn test_adjust_clear_nullable_and_disable_stop() {
        let patch: AdjustGridRequest = serde_json::from_str(
            r#"{"stop_mode":"none","stop_lower_price":null,"trailing_step_limit":null}"#,
        )
        .unwrap();
        assert_eq!(patch.stop_mode, Some(StopMode::None));
        assert_eq!(patch.stop_lower_price, Some(None));
        assert_eq!(patch.trailing_step_limit, Some(None));
        assert_eq!(patch.max_adverse_funding_apr, None);

        let store = Arc::new(GridStore::open_in_memory().unwrap());
        let (eng, sim) = make_sim_engine(store);
        eng.init().await.unwrap();
        sim.step_price("HYPE-USD", 75.0);

        let mut cfg = base_cfg();
        cfg.id = "g-adj-clear".into();
        cfg.lower_price = 70.0;
        cfg.upper_price = 80.0;
        cfg.stop_mode = StopMode::SoftStop;
        cfg.stop_lower_price = Some(68.0);
        cfg.trailing_step_limit = Some(5);
        cfg.max_adverse_funding_apr = Some(40.0);

        eng.create_grid(CreateGridRequest {
            config: cfg,
            auto_start: true,
        })
        .await
        .unwrap();

        let rec = eng.adjust_grid("g-adj-clear", patch).await.unwrap();
        assert_eq!(rec.config.stop_mode, StopMode::None);
        assert_eq!(rec.config.stop_lower_price, None);
        assert_eq!(rec.config.trailing_step_limit, None);
        assert_eq!(rec.config.max_adverse_funding_apr, Some(40.0));
    }

    #[tokio::test]
    async fn test_scheme1_overlay_shadow_and_guards() {
        let store = Arc::new(GridStore::open_in_memory().unwrap());
        let (eng, sim) = make_sim_engine(store);
        eng.init().await.unwrap();
        sim.step_price("HYPE-USD", 75.0);

        // 1. Live mode targeting an unconfigured / credential-less venue must be rejected
        let mut live_cfg = base_cfg();
        live_cfg.id = "g-ov-live-reject".into();
        live_cfg.overlay.mode = OverlayMode::Live;
        live_cfg.overlay.venue = Some(VenueId::Hyperliquid);
        assert!(eng
            .create_grid(CreateGridRequest {
                config: live_cfg,
                auto_start: true,
            })
            .await
            .is_err());

        // 2. Shadow mode on a distinct venue creates cleanly and evaluates during reconcile
        let mut cfg = base_cfg();
        cfg.id = "g-ov-shadow".into();
        cfg.lower_price = 70.0;
        cfg.upper_price = 80.0;
        cfg.overlay.mode = OverlayMode::Shadow;
        cfg.overlay.venue = Some(VenueId::Hyperliquid);

        eng.create_grid(CreateGridRequest {
            config: cfg,
            auto_start: true,
        })
        .await
        .unwrap();

        let v = eng.get_grid_view("g-ov-shadow").unwrap();
        assert_eq!(v.record.config.overlay.mode, OverlayMode::Shadow);
        assert!(v.record.overlay_state.last_eval_ts > 0);
        assert_eq!(v.record.overlay_state.resolved_symbol.as_deref(), Some("HYPE"));

        // 3. Turning overlay off via adjust resets phase cleanly to Off
        let patch: AdjustGridRequest = serde_json::from_str(
            r#"{"overlay":{"mode":"off","venue":null}}"#,
        )
        .unwrap();
        let rec = eng.adjust_grid("g-ov-shadow", patch).await.unwrap();
        assert_eq!(rec.config.overlay.mode, OverlayMode::Off);
        assert_eq!(rec.overlay_state.phase, OverlayPhase::Off);
    }

    #[tokio::test]
    async fn test_scheme1_overlay_live_end_to_end_lifecycle_and_safety() {
        let store = Arc::new(GridStore::open_in_memory().unwrap());
        let specs: SharedSpecs = Arc::new(RwLock::new(HashMap::new()));
        let bbos: SharedBbos = Arc::new(RwLock::new(HashMap::new()));

        let bulk = Arc::new(SimVenue::new_with_venue(
            VenueId::Bulk,
            specs.clone(),
            bbos.clone(),
            1000.0,
            "HYPE-USD",
            65.50,
            true,
        ));
        let hl = Arc::new(SimVenue::new_with_venue(
            VenueId::Hyperliquid,
            specs.clone(),
            bbos.clone(),
            600.0,
            "HYPE",
            65.50,
            true,
        ));
        let lighter_ro = Arc::new(SimVenue::new_with_venue(
            VenueId::Lighter,
            specs.clone(),
            bbos.clone(),
            200.0,
            "HYPE",
            65.50,
            false,
        ));

        let build_eng = |st: Arc<GridStore>| {
            let mut venues: HashMap<VenueId, Arc<dyn GridVenue>> = HashMap::new();
            venues.insert(VenueId::Bulk, bulk.clone());
            venues.insert(VenueId::Hyperliquid, hl.clone());
            venues.insert(VenueId::Lighter, lighter_ro.clone());
            let limits = EngineLimits {
                live_trading: true,
                max_grid_margin_usd: 5000.0,
                max_total_margin_usd: 10000.0,
                reconcile_interval_secs: 5,
                accounting_interval_secs: 60,
                degraded_alert_after_secs: 300,
                max_venue_twe: 4.0,
                min_venue_free_margin_ratio: 0.20,
            };
            let alerter = Arc::new(Alerter::new(AlertConfig::default()));
            let e = GridEngine::new(limits, venues, specs.clone(), bbos.clone(), st, alerter);
            e.set_external_guard_paths(String::new(), String::new());
            e
        };

        let eng = build_eng(store.clone());
        eng.init().await.unwrap();

        // 1. Live mode on credential-less Lighter must fail
        let mut bad_cfg = base_cfg();
        bad_cfg.id = "g-live-bad-creds".into();
        bad_cfg.venue = VenueId::Bulk;
        bad_cfg.overlay.mode = OverlayMode::Live;
        bad_cfg.overlay.venue = Some(VenueId::Lighter);
        assert!(eng
            .create_grid(CreateGridRequest {
                config: bad_cfg,
                auto_start: true,
            })
            .await
            .is_err());

        // 2. Unowned external position on HL must block enabling Live!
        hl.set_position("HYPE", 2.0, 65.50);
        let mut ext_cfg = base_cfg();
        ext_cfg.id = "g-live-ext-conflict".into();
        ext_cfg.venue = VenueId::Bulk;
        ext_cfg.overlay.mode = OverlayMode::Live;
        ext_cfg.overlay.venue = Some(VenueId::Hyperliquid);
        assert!(eng
            .create_grid(CreateGridRequest {
                config: ext_cfg,
                auto_start: true,
            })
            .await
            .is_err());
        hl.set_position("HYPE", 0.0, 65.50);

        // 3. Adopt underwater Bulk HYPE-USD position (5.0768 HYPE @ 73.81, mark=65.50, range=[73, 82])
        bulk.set_position("HYPE-USD", 5.0768, 73.81);
        bulk.step_price("HYPE-USD", 65.50);
        hl.step_price("HYPE", 65.50);

        // Seed bearish regime (EMA2d < EMA7d, mark < EMA7d * 0.98)
        eng.regimes.write().insert(
            (VenueId::Bulk, "HYPE-USD".into()),
            RegimeMetrics {
                ema_fast_2d: 66.94,
                ema_slow_7d: 67.84,
                efficiency_ratio_7d: 0.25,
                donchian_high_10d: 72.0,
                donchian_low_10d: 66.0,
                ..RegimeMetrics::default()
            },
        );

        let mut cfg = base_cfg();
        cfg.id = "g-live-hype".into();
        cfg.venue = VenueId::Bulk;
        cfg.symbol = "HYPE-USD".into();
        cfg.lower_price = 73.0;
        cfg.upper_price = 82.0;
        cfg.total_margin_usd = 400.0;
        cfg.overlay.mode = OverlayMode::Live;
        cfg.overlay.venue = Some(VenueId::Hyperliquid);
        cfg.overlay.margin_budget_usd = 80.0;
        cfg.overlay.leverage = 5; // isolated cap = 80 * 5 * 0.9 = $360
        cfg.overlay.rebalance_cooldown_secs = 0;

        eng.create_grid(CreateGridRequest {
            config: cfg,
            auto_start: true,
        })
        .await
        .unwrap();

        // Live protective short must have executed on Hyperliquid!
        let hl_acct = hl.fetch_account_snapshot().await.unwrap();
        let hl_pos = hl_acct
            .positions
            .get("HYPE")
            .expect("expected live protective short on Hyperliquid");
        assert!(hl_pos.qty < -1.0, "expected short qty, got {}", hl_pos.qty);
        assert!(
            hl_pos.qty.abs() * 65.50 <= 360.5,
            "notional must respect isolated margin cap"
        );
        let v1 = eng.get_grid_view("g-live-hype").unwrap();
        assert_eq!(v1.record.overlay_state.phase, OverlayPhase::ProtectiveHedge);
        assert!(v1.record.overlay_state.live_adopted);
        assert_eq!(v1.record.overlay_state.live_trades, 1);
        assert!(v1.record.overlay_state.suggest_pause_grid_entries);
        assert!(v1.record.overlay_state.conflict_reason.is_none());

        // 4. Second reconcile must NOT self-conflict and must NOT churn!
        eng.reconcile_grid("g-live-hype").await;
        let v2 = eng.get_grid_view("g-live-hype").unwrap();
        assert_eq!(v2.record.overlay_state.phase, OverlayPhase::ProtectiveHedge);
        assert!(v2.record.overlay_state.conflict_reason.is_none());
        assert_eq!(v2.record.overlay_state.live_trades, 1);

        // 5. Simulate FULL RESTART: new engine loading same SQLite must recognize its own live overlay leg!
        let eng2 = build_eng(store.clone());
        eng2.init().await.unwrap();
        eng2.regimes.write().insert(
            (VenueId::Bulk, "HYPE-USD".into()),
            RegimeMetrics {
                ema_fast_2d: 66.94,
                ema_slow_7d: 67.84,
                efficiency_ratio_7d: 0.25,
                donchian_high_10d: 72.0,
                donchian_low_10d: 66.0,
                ..RegimeMetrics::default()
            },
        );
        eng2.reconcile_grid("g-live-hype").await;
        let v_restart = eng2.get_grid_view("g-live-hype").unwrap();
        assert_eq!(
            v_restart.record.overlay_state.phase,
            OverlayPhase::ProtectiveHedge
        );
        assert!(v_restart.record.overlay_state.conflict_reason.is_none());
        assert!(v_restart.record.overlay_state.live_adopted);

        // 6. Strong favorable rebound -> unwinds live protective short back to 0!
        bulk.step_price("HYPE-USD", 71.0);
        hl.step_price("HYPE", 71.0);
        eng2.regimes.write().insert(
            (VenueId::Bulk, "HYPE-USD".into()),
            RegimeMetrics {
                ema_fast_2d: 69.5,
                ema_slow_7d: 68.5,
                efficiency_ratio_7d: 0.28,
                donchian_high_10d: 73.0,
                donchian_low_10d: 64.0,
                ..RegimeMetrics::default()
            },
        );
        eng2.reconcile_grid("g-live-hype").await;
        let hl_after_unwind = hl.fetch_account_snapshot().await.unwrap();
        assert!(
            hl_after_unwind.positions.get("HYPE").is_none(),
            "protective short must unwind cleanly on favorable_strong"
        );
        let v_unwind = eng2.get_grid_view("g-live-hype").unwrap();
        assert_eq!(v_unwind.record.overlay_state.phase, OverlayPhase::IdleDeadzone);
        assert!(!v_unwind.record.overlay_state.live_adopted);
        assert_eq!(v_unwind.record.overlay_state.live_trades, 2);

        // 7. Re-open on another crash, then test Live -> Off auto-flatten via adjust_grid!
        bulk.step_price("HYPE-USD", 64.0);
        hl.step_price("HYPE", 64.0);
        eng2.regimes.write().insert(
            (VenueId::Bulk, "HYPE-USD".into()),
            RegimeMetrics {
                ema_fast_2d: 66.0,
                ema_slow_7d: 67.5,
                efficiency_ratio_7d: 0.30,
                donchian_high_10d: 72.0,
                donchian_low_10d: 65.0,
                ..RegimeMetrics::default()
            },
        );
        eng2.reconcile_grid("g-live-hype").await;
        assert!(hl.fetch_account_snapshot().await.unwrap().positions.get("HYPE").is_some());

        let patch_off: AdjustGridRequest =
            serde_json::from_str(r#"{"overlay":{"mode":"off","venue":null}}"#).unwrap();
        eng2.adjust_grid("g-live-hype", patch_off).await.unwrap();
        assert!(
            hl.fetch_account_snapshot().await.unwrap().positions.get("HYPE").is_none(),
            "switching Live -> Off must auto-flatten live overlay position"
        );

        // 8. Re-enable Live with tight $40 budget, trigger stop-out on violent squeeze -> emergency flatten & halt!
        let patch_tight: AdjustGridRequest = serde_json::from_str(
            r#"{"overlay":{"mode":"live","venue":"hyperliquid","margin_budget_usd":40,"leverage":5,"rebalance_cooldown_secs":0}}"#,
        )
        .unwrap();
        eng2.adjust_grid("g-live-hype", patch_tight).await.unwrap();
        assert!(hl.fetch_account_snapshot().await.unwrap().positions.get("HYPE").is_some());

        // Spike HL HYPE price against our short so uPnL drops below -85% of $40 (-$34)
        hl.step_price("HYPE", 85.0);
        eng2.reconcile_grid("g-live-hype").await;
        assert!(
            hl.fetch_account_snapshot().await.unwrap().positions.get("HYPE").is_none(),
            "isolated 85% budget stop-out must emergency-flatten overlay leg"
        );
        // Cumulative budget is now exhausted -> even if price crashes again, must NOT re-open!
        hl.step_price("HYPE", 63.0);
        bulk.step_price("HYPE-USD", 63.0);
        eng2.reconcile_grid("g-live-hype").await;
        assert!(
            hl.fetch_account_snapshot().await.unwrap().positions.get("HYPE").is_none(),
            "cumulative 85% budget exhaustion must halt further opens until operator raises budget"
        );

        // 9. Raise budget to $300 -> re-opens cleanly, then stop_grid(flatten=true) flattens BOTH venues!
        let patch_resume: AdjustGridRequest = serde_json::from_str(
            r#"{"overlay":{"mode":"live","venue":"hyperliquid","margin_budget_usd":300,"leverage":5,"rebalance_cooldown_secs":0}}"#,
        )
        .unwrap();
        eng2.adjust_grid("g-live-hype", patch_resume).await.unwrap();
        assert!(hl.fetch_account_snapshot().await.unwrap().positions.get("HYPE").is_some());

        eng2.stop_grid("g-live-hype", true, "test_full_stop")
            .await
            .unwrap();
        assert!(bulk.fetch_account_snapshot().await.unwrap().positions.get("HYPE-USD").is_none());
        assert!(hl.fetch_account_snapshot().await.unwrap().positions.get("HYPE").is_none());
    }

    #[tokio::test]
    async fn test_issue03_overlay_unconfirmed_flatten_retains_ownership_across_failures_restarts_and_venue_switch() {
        let store = Arc::new(GridStore::open_in_memory().unwrap());
        let specs: SharedSpecs = Arc::new(RwLock::new(HashMap::new()));
        let bbos: SharedBbos = Arc::new(RwLock::new(HashMap::new()));

        let bulk = Arc::new(SimVenue::new_with_venue(
            VenueId::Bulk,
            specs.clone(),
            bbos.clone(),
            1000.0,
            "HYPE-USD",
            65.50,
            true,
        ));
        let hl = Arc::new(SimVenue::new_with_venue(
            VenueId::Hyperliquid,
            specs.clone(),
            bbos.clone(),
            600.0,
            "HYPE",
            65.50,
            true,
        ));
        let arcus = Arc::new(SimVenue::new_with_venue(
            VenueId::Arcus,
            specs.clone(),
            bbos.clone(),
            600.0,
            "HYPE",
            65.50,
            true,
        ));

        let build_eng = |st: Arc<GridStore>| {
            let mut venues: HashMap<VenueId, Arc<dyn GridVenue>> = HashMap::new();
            venues.insert(VenueId::Bulk, bulk.clone());
            venues.insert(VenueId::Hyperliquid, hl.clone());
            venues.insert(VenueId::Arcus, arcus.clone());
            let limits = EngineLimits {
                live_trading: true,
                max_grid_margin_usd: 5000.0,
                max_total_margin_usd: 10000.0,
                reconcile_interval_secs: 5,
                accounting_interval_secs: 60,
                degraded_alert_after_secs: 300,
                max_venue_twe: 4.0,
                min_venue_free_margin_ratio: 0.20,
            };
            let alerter = Arc::new(Alerter::new(AlertConfig::default()));
            let e = GridEngine::new(limits, venues, specs.clone(), bbos.clone(), st, alerter);
            e.set_external_guard_paths(String::new(), String::new());
            e
        };

        let eng = build_eng(store.clone());
        eng.init().await.unwrap();

        // Seed heavy underwater long inventory + bearish regime so protective hedge short fires on HL
        bulk.set_position("HYPE-USD", 6.0, 75.0);
        eng.regimes.write().insert(
            (VenueId::Bulk, "HYPE-USD".into()),
            RegimeMetrics {
                ema_fast_2d: 66.94,
                ema_slow_7d: 67.84,
                efficiency_ratio_7d: 0.25,
                donchian_high_10d: 72.0,
                donchian_low_10d: 66.0,
                ..RegimeMetrics::default()
            },
        );

        let mut cfg = base_cfg();
        cfg.id = "g-ov-safe".into();
        cfg.venue = VenueId::Bulk;
        cfg.symbol = "HYPE-USD".into();
        cfg.lower_price = 73.0;
        cfg.upper_price = 82.0;
        cfg.total_margin_usd = 400.0;
        cfg.overlay.mode = OverlayMode::Live;
        cfg.overlay.venue = Some(VenueId::Hyperliquid);
        cfg.overlay.margin_budget_usd = 120.0;
        cfg.overlay.leverage = 5;
        cfg.overlay.rebalance_cooldown_secs = 0;

        eng.create_grid(CreateGridRequest {
            config: cfg,
            auto_start: true,
        })
        .await
        .unwrap();

        let init_ov_qty = hl
            .fetch_account_snapshot()
            .await
            .unwrap()
            .positions
            .get("HYPE")
            .expect("HL hedge short must exist")
            .qty;
        assert!(init_ov_qty < -0.5);

        // 1. Venue switch (`adjust_grid` HL -> Arcus) while HL reads FAIL:
        //    MUST retain HL ownership & pending_flatten_venue, pause Arcus leg, and record error!
        hl.set_fail_reads(true);
        let patch_switch: AdjustGridRequest = serde_json::from_str(
            r#"{"overlay":{"mode":"live","venue":"arcus","margin_budget_usd":120,"leverage":5,"rebalance_cooldown_secs":0}}"#,
        )
        .unwrap();
        let rec_sw = eng.adjust_grid("g-ov-safe", patch_switch).await.unwrap();
        assert!(rec_sw.overlay_state.live_adopted, "ownership must be preserved");
        assert!(rec_sw.overlay_state.live_qty.abs() > 0.5, "live_qty must NOT be zeroed");
        assert_eq!(rec_sw.overlay_state.pending_flatten_venue, Some(VenueId::Hyperliquid));
        assert_eq!(rec_sw.overlay_state.pending_flatten_symbol.as_deref(), Some("HYPE"));
        assert!(rec_sw.overlay_state.last_exec_error.is_some());
        // Arcus new leg must stay PAUSED while HL old leg is unconfirmed!
        assert!(arcus.fetch_account_snapshot().await.unwrap().positions.get("HYPE").is_none());

        // 2. Partial fill recovery on HL (cap each IOC to 0.2 HYPE -> 5 attempts close 1.0, leaving remainder!)
        hl.set_fail_reads(false);
        hl.set_max_ioc_fill_qty(Some(0.2));
        eng.reconcile_all().await;
        let rec_part = eng.get_grid_view("g-ov-safe").unwrap().record;
        let hl_rem = hl
            .fetch_account_snapshot()
            .await
            .unwrap()
            .positions
            .get("HYPE")
            .map(|p| p.qty)
            .unwrap_or(0.0);
        assert!(hl_rem.abs() > 0.1, "partial flatten should leave confirmed remainder");
        assert!(rec_part.overlay_state.has_pending_flatten());
        assert!((rec_part.overlay_state.live_qty - hl_rem).abs() < 1e-4);
        assert!(arcus.fetch_account_snapshot().await.unwrap().positions.get("HYPE").is_none());

        // 3. Now stop_grid(flatten=true) while HL fails reads again -> MUST still retain HL pending_flatten!
        hl.set_max_ioc_fill_qty(None);
        hl.set_fail_reads(true);
        let rec_stop = eng.stop_grid("g-ov-safe", true, "test_stop_fail").await.unwrap();
        assert_eq!(rec_stop.status, GridStatus::Stopped);
        assert!(rec_stop.overlay_state.live_adopted);
        assert!(rec_stop.overlay_state.has_pending_flatten());
        assert!(!rec_stop.overlay_state.last_reason.contains("已同步平掉"));

        // 4. Simulate full process RESTART on the same SQLite store -> once HL reads recover,
        //    `reconcile_all()` automatically finishes flattening the Stopped grid's HL leg and clears ownership!
        hl.set_fail_reads(false);
        let eng_restarted = build_eng(store.clone());
        eng_restarted.init().await.unwrap();
        let pre_rec = eng_restarted.get_grid_view("g-ov-safe").unwrap().record;
        assert!(pre_rec.overlay_state.has_pending_flatten());

        eng_restarted.reconcile_all().await;
        let post_rec = eng_restarted.get_grid_view("g-ov-safe").unwrap().record;
        assert!(!post_rec.overlay_state.has_pending_flatten());
        assert!(!post_rec.overlay_state.live_adopted);
        assert!(post_rec.overlay_state.live_qty.abs() < 1e-9);
        assert!(hl.fetch_account_snapshot().await.unwrap().positions.get("HYPE").is_none());
    }

    #[tokio::test]
    async fn test_issue03_second_switch_to_off_preserves_pending_hl_flatten() {
        let store = Arc::new(GridStore::open_in_memory().unwrap());
        let specs: SharedSpecs = Arc::new(RwLock::new(HashMap::new()));
        let bbos: SharedBbos = Arc::new(RwLock::new(HashMap::new()));

        let bulk = Arc::new(SimVenue::new_with_venue(
            VenueId::Bulk,
            specs.clone(),
            bbos.clone(),
            1000.0,
            "HYPE-USD",
            65.50,
            true,
        ));
        let hl = Arc::new(SimVenue::new_with_venue(
            VenueId::Hyperliquid,
            specs.clone(),
            bbos.clone(),
            600.0,
            "HYPE",
            65.50,
            true,
        ));
        let arcus = Arc::new(SimVenue::new_with_venue(
            VenueId::Arcus,
            specs.clone(),
            bbos.clone(),
            600.0,
            "HYPE",
            65.50,
            true,
        ));

        let mut venues: HashMap<VenueId, Arc<dyn GridVenue>> = HashMap::new();
        venues.insert(VenueId::Bulk, bulk.clone());
        venues.insert(VenueId::Hyperliquid, hl.clone());
        venues.insert(VenueId::Arcus, arcus.clone());
        let limits = EngineLimits {
            live_trading: true,
            max_grid_margin_usd: 5000.0,
            max_total_margin_usd: 10000.0,
            reconcile_interval_secs: 5,
            accounting_interval_secs: 60,
            degraded_alert_after_secs: 300,
            max_venue_twe: 4.0,
            min_venue_free_margin_ratio: 0.20,
        };
        let alerter = Arc::new(Alerter::new(AlertConfig::default()));
        let eng = GridEngine::new(limits, venues, specs.clone(), bbos.clone(), store, alerter);
        eng.set_external_guard_paths(String::new(), String::new());
        eng.init().await.unwrap();

        bulk.set_position("HYPE-USD", 6.0, 75.0);
        eng.regimes.write().insert(
            (VenueId::Bulk, "HYPE-USD".into()),
            RegimeMetrics {
                ema_fast_2d: 66.94,
                ema_slow_7d: 67.84,
                efficiency_ratio_7d: 0.25,
                donchian_high_10d: 72.0,
                donchian_low_10d: 66.0,
                ..RegimeMetrics::default()
            },
        );

        let mut cfg = base_cfg();
        cfg.id = "g-ov-2nd".into();
        cfg.venue = VenueId::Bulk;
        cfg.symbol = "HYPE-USD".into();
        cfg.lower_price = 73.0;
        cfg.upper_price = 82.0;
        cfg.total_margin_usd = 400.0;
        cfg.overlay.mode = OverlayMode::Live;
        cfg.overlay.venue = Some(VenueId::Hyperliquid);
        cfg.overlay.margin_budget_usd = 120.0;
        cfg.overlay.leverage = 5;
        cfg.overlay.rebalance_cooldown_secs = 0;

        eng.create_grid(CreateGridRequest {
            config: cfg,
            auto_start: true,
        })
        .await
        .unwrap();

        // First switch: HL -> Arcus while HL reads FAIL
        hl.set_fail_reads(true);
        let patch_switch: AdjustGridRequest = serde_json::from_str(
            r#"{"overlay":{"mode":"live","venue":"arcus","margin_budget_usd":120,"leverage":5,"rebalance_cooldown_secs":0}}"#,
        )
        .unwrap();
        let rec1 = eng.adjust_grid("g-ov-2nd", patch_switch).await.unwrap();
        assert_eq!(rec1.overlay_state.pending_flatten_venue, Some(VenueId::Hyperliquid));

        // Second switch: Arcus -> Off while HL reads STILL FAIL -> MUST keep HL pending_flatten!
        let off: AdjustGridRequest = serde_json::from_str(r#"{"overlay":{"mode":"off"}}"#).unwrap();
        let rec2 = eng.adjust_grid("g-ov-2nd", off).await.unwrap();
        assert_eq!(
            rec2.overlay_state.pending_flatten_venue,
            Some(VenueId::Hyperliquid),
            "second switch to Off must NOT drop pending HL leg!"
        );
        assert!(rec2.overlay_state.live_adopted);

        // Once HL reads recover, reconcile_all cleanly flattens HL to 0 and clears ownership!
        hl.set_fail_reads(false);
        eng.reconcile_all().await;
        let rem = hl
            .fetch_account_snapshot()
            .await
            .unwrap()
            .positions
            .get("HYPE")
            .map(|p| p.qty)
            .unwrap_or(0.0);
        assert!(rem.abs() < 1e-6, "HL position must be flat, remaining={rem}");
        let latest = eng.get_grid_view("g-ov-2nd").unwrap().record;
        assert_eq!(latest.overlay_state.pending_flatten_venue, None);
        assert!(!latest.overlay_state.live_adopted);
    }
}
