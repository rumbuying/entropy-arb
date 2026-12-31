use crate::carry::FundingCarryEngine;
use crate::oms::{OrderManager, QuoteSlotKey, SlotState};
use crate::pricing::{compute_maker_quotes, DualEwmaBasis, LeaderToxicGuard, UsdgBasisTracker};
use crate::risk::RiskManager;
use arb_core::{
    now_us, AssetClass, BboSnapshot, BotConfig, FillEvent, OrderStatus, Side, SymbolConfig,
    VenueId,
};
use arb_telemetry::{EquityLogRecord, Telemetry, TradeLogRecord};
use arb_venues::{
    ExchangeAdapter, MakerOrderReq, MarketEvent, ModifyOrderReq, PrivateEvent, SharedBooks,
    SharedSpecs, TakerOrderReq,
};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tracing::{debug, error, info, warn};

/// Pending sub-minimum dust delta waiting to aggregate before hitting hedge venue.
#[derive(Debug, Default)]
struct PendingDust {
    signed_qty: f64,
    first_ts_us: i64,
    retry_after_us: i64,
    fail_streak: u32,
    weighted_px_num: f64,
    weighted_px_den: f64,
    maker_fee_usd: f64,
    last_maker_venue: Option<VenueId>,
}

/// Weighted-average entry basis lot persisted per (maker_venue, symbol).
#[derive(Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct EntryBasisLot {
    /// Signed base position on `maker_venue` (+long maker / -short maker)
    pub signed_qty: f64,
    /// Weighted average `(maker_fill_px / hedge_fill_px - 1.0) * 1e4` in bps
    pub avg_entry_basis_bps: f64,
}

/// Disk-persisted Entry-Basis tracker so restarts preserve exact unwind profit floors.
#[derive(Debug)]
struct EntryBasisStore {
    lots: HashMap<(VenueId, String), EntryBasisLot>,
    path: String,
}

impl EntryBasisStore {
    fn parse_venue(s: &str) -> Option<VenueId> {
        match s {
            "arcus" => Some(VenueId::Arcus),
            "lighter-rh" => Some(VenueId::LighterRh),
            "lighter-main" => Some(VenueId::LighterMain),
            "entropy-io" => Some(VenueId::EntropyIo),
            "hl-main" => Some(VenueId::HlMain),
            "hl-xyz" => Some(VenueId::HlXyz),
            "binance-f" => Some(VenueId::BinanceF),
            _ => None,
        }
    }

    fn load(path: String) -> Self {
        let mut lots = HashMap::new();
        if let Ok(raw) = std::fs::read_to_string(&path) {
            match serde_json::from_str::<HashMap<String, EntryBasisLot>>(&raw) {
                Ok(map) => {
                    for (k, lot) in map {
                        if let Some((v_str, sym)) = k.split_once(':') {
                            if let Some(vid) = Self::parse_venue(v_str) {
                                if lot.signed_qty.abs() > 1e-9 && lot.avg_entry_basis_bps.is_finite()
                                {
                                    lots.insert((vid, sym.to_string()), lot);
                                }
                            }
                        }
                    }
                    info!(
                        "[entry-basis] restored {} persisted lot(s) from {}",
                        lots.len(),
                        path
                    );
                }
                Err(e) => warn!("[entry-basis] failed to parse {}: {}", path, e),
            }
        }
        Self { lots, path }
    }

    fn persist(&self) {
        if self.path.is_empty() {
            return;
        }
        let wire: HashMap<String, EntryBasisLot> = self
            .lots
            .iter()
            .map(|((v, s), &lot)| (format!("{}:{}", v.as_str(), s), lot))
            .collect();
        if let Ok(json) = serde_json::to_string_pretty(&wire) {
            if let Some(parent) = std::path::Path::new(&self.path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let tmp = format!("{}.tmp", self.path);
            if std::fs::write(&tmp, json).is_ok() {
                let _ = std::fs::rename(&tmp, &self.path);
            }
        }
    }

    fn record_hedged_fill(
        &mut self,
        maker_venue: VenueId,
        symbol: &str,
        maker_signed_qty: f64,
        maker_px: f64,
        hedge_px: f64,
    ) -> Option<f64> {
        if maker_px <= 0.0 || hedge_px <= 0.0 || maker_signed_qty.abs() <= 1e-12 {
            return None;
        }
        let fill_basis_bps = (maker_px / hedge_px - 1.0) * 1e4;
        if !fill_basis_bps.is_finite() || fill_basis_bps.abs() > 5000.0 {
            return None;
        }
        let key = (maker_venue, symbol.to_string());
        let updated = match self.lots.get(&key).copied() {
            None => Some(EntryBasisLot {
                signed_qty: maker_signed_qty,
                avg_entry_basis_bps: fill_basis_bps,
            }),
            Some(prev) if prev.signed_qty.abs() < 1e-9 => Some(EntryBasisLot {
                signed_qty: maker_signed_qty,
                avg_entry_basis_bps: fill_basis_bps,
            }),
            Some(prev) if prev.signed_qty.signum() == maker_signed_qty.signum() => {
                let new_q = prev.signed_qty + maker_signed_qty;
                let new_eb = (prev.signed_qty.abs() * prev.avg_entry_basis_bps
                    + maker_signed_qty.abs() * fill_basis_bps)
                    / new_q.abs();
                Some(EntryBasisLot {
                    signed_qty: new_q,
                    avg_entry_basis_bps: new_eb,
                })
            }
            Some(prev) => {
                let new_q = prev.signed_qty + maker_signed_qty;
                if new_q.abs() < 1e-9 {
                    None
                } else if new_q.signum() == prev.signed_qty.signum() {
                    Some(EntryBasisLot {
                        signed_qty: new_q,
                        avg_entry_basis_bps: prev.avg_entry_basis_bps,
                    })
                } else {
                    Some(EntryBasisLot {
                        signed_qty: new_q,
                        avg_entry_basis_bps: fill_basis_bps,
                    })
                }
            }
        };
        let out = match updated {
            Some(lot) => {
                self.lots.insert(key, lot);
                Some(lot.avg_entry_basis_bps)
            }
            None => {
                self.lots.remove(&key);
                None
            }
        };
        self.persist();
        out
    }

    fn get_for_pos(&self, maker_venue: VenueId, symbol: &str, live_maker_pos: f64) -> Option<f64> {
        if live_maker_pos.abs() <= 1e-12 {
            return None;
        }
        let lot = self.lots.get(&(maker_venue, symbol.to_string()))?;
        if lot.signed_qty.abs() > 1e-12 && lot.signed_qty.signum() == live_maker_pos.signum() {
            Some(lot.avg_entry_basis_bps)
        } else {
            None
        }
    }

    fn sync_with_live_positions(
        &mut self,
        synced_venues: &[VenueId],
        live_positions: &HashMap<(VenueId, String), f64>,
    ) {
        let mut changed = false;
        self.lots.retain(|key, lot| {
            if !synced_venues.contains(&key.0) {
                return true; // don't prune lots for a venue whose snapshot didn't arrive this cycle
            }
            let live_q = live_positions.get(key).copied().unwrap_or(0.0);
            let keep = live_q.abs() > 1e-9 && live_q.signum() == lot.signed_qty.signum();
            if !keep {
                changed = true;
            }
            keep
        });
        if changed {
            self.persist();
        }
    }
}

/// Per-symbol leader toxic defense & short-horizon alpha state with sticky 1.5s hard-pull storm cooldowns.
#[derive(Debug, Clone, Copy, Default)]
struct ToxicSymbolState {
    widen_bid_bps: f64,
    widen_ask_bps: f64,
    alpha_bps: f64,
    widen_updated_us: i64,
    pull_bid_until_us: i64,
    pull_ask_until_us: i64,
}

pub struct ArbEngine {
    pub cfg: BotConfig,
    pub shadow_mode: bool,
    pub books: SharedBooks,
    pub specs: SharedSpecs,
    pub adapters: HashMap<VenueId, Arc<dyn ExchangeAdapter>>,
    pub telemetry: Arc<Telemetry>,
    pub risk: Arc<Mutex<RiskManager>>,
    pub oms: Arc<Mutex<OrderManager>>,
    basis: Mutex<HashMap<(VenueId, VenueId, String), DualEwmaBasis>>,
    usdg_tracker: Mutex<UsdgBasisTracker>,
    entry_basis: Mutex<EntryBasisStore>,
    toxic_guards: Mutex<HashMap<(VenueId, String), LeaderToxicGuard>>,
    /// Latest leader toxic widen & sticky hard-pull windows per symbol
    toxic_state: Arc<Mutex<HashMap<String, ToxicSymbolState>>>,
    /// Latest hourly funding rate (fraction) per (venue, symbol)
    funding_hourly: Mutex<HashMap<(VenueId, String), f64>>,
    /// Pending dust deltas per symbol
    dust: Arc<Mutex<HashMap<String, PendingDust>>>,
    /// Per-symbol serialize hedge lock to avoid double-hedging overlapping fills
    hedge_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Post-fill same-side cooldown timestamp (us) to avoid machine-gun sweeps during cascades
    last_fill_side_us: Mutex<HashMap<(VenueId, String, Side), i64>>,
    /// Per-venue Maker rate-limit / L1 congestion backoff: (backoff_until_us, consecutive_streak)
    venue_backoff: Arc<Mutex<HashMap<VenueId, (i64, u32)>>>,
    sym_map: HashMap<String, SymbolConfig>,
    cloid_seq: AtomicU64,
    /// Single-flight guard so background reconcile_once tasks never overlap
    reconcile_in_flight: AtomicBool,
    /// Shadow virtual quotes for dry-run telemetry
    shadow_last_log_us: Mutex<HashMap<String, i64>>,
    /// Mode A — 24/7 Funding-Rate + Basis Carry Allocator (optional)
    carry: Option<Arc<FundingCarryEngine>>,
}

impl ArbEngine {
    pub fn new(
        cfg: BotConfig,
        shadow_mode: bool,
        books: SharedBooks,
        specs: SharedSpecs,
        adapters: HashMap<VenueId, Arc<dyn ExchangeAdapter>>,
        telemetry: Arc<Telemetry>,
    ) -> Arc<Self> {
        let ignored_venue_sets = cfg.general.ignored_venue_sets();
        let risk = RiskManager::new(cfg.risk.clone(), cfg.general.ignored_symbols.clone())
            .with_ignored_venue_symbols(ignored_venue_sets.clone());
        let mut sym_map = HashMap::new();
        for s in &cfg.symbols {
            if s.enabled && !risk.is_ignored(&s.symbol) {
                sym_map.insert(s.symbol.clone(), s.clone());
            }
        }
        let entry_basis_path = format!("{}/entry_basis.json", cfg.telemetry.log_dir);
        let entry_basis = EntryBasisStore::load(entry_basis_path);
        let risk_arc = Arc::new(Mutex::new(risk));

        // Mode A Carry engine: strictly disjoint from ignored_symbols AND active opening Mode B symbols!
        // Mode B symbols set to `reduce_only = true` are NOT statically excluded so they can graduate
        // into Mode A Carry automatically once their remaining Mode B lot unwinds to flat (protected
        // dynamically by `has_any_open_position` + `is_carry_active_symbol`).
        let carry = if cfg.carry.enabled {
            let mut excluded: HashSet<String> = cfg
                .general
                .ignored_symbols
                .iter()
                .map(|s| s.to_uppercase())
                .collect();
            for (sym, sc) in &sym_map {
                if !sc.reduce_only {
                    excluded.insert(sym.to_uppercase());
                }
            }
            let mode_b_syms: HashSet<String> =
                sym_map.keys().map(|s| s.to_uppercase()).collect();
            Some(FundingCarryEngine::new(
                cfg.carry.clone(),
                cfg.general.book_stale_ms,
                shadow_mode,
                &cfg.telemetry.log_dir,
                excluded,
                mode_b_syms,
                ignored_venue_sets,
                Arc::clone(&books),
                Arc::clone(&specs),
                adapters.clone(),
                Arc::clone(&risk_arc),
                Arc::clone(&telemetry),
            ))
        } else {
            None
        };

        Arc::new(Self {
            cfg,
            shadow_mode,
            books,
            specs,
            adapters,
            telemetry,
            risk: risk_arc,
            oms: Arc::new(Mutex::new(OrderManager::new())),
            basis: Mutex::new(HashMap::new()),
            usdg_tracker: Mutex::new(UsdgBasisTracker::default()),
            entry_basis: Mutex::new(entry_basis),
            toxic_guards: Mutex::new(HashMap::new()),
            toxic_state: Arc::new(Mutex::new(HashMap::new())),
            funding_hourly: Mutex::new(HashMap::new()),
            dust: Arc::new(Mutex::new(HashMap::new())),
            hedge_locks: Mutex::new(HashMap::new()),
            last_fill_side_us: Mutex::new(HashMap::new()),
            venue_backoff: Arc::new(Mutex::new(HashMap::new())),
            sym_map,
            cloid_seq: AtomicU64::new((now_us().max(1) as u64) & 0xFFFF_FFFF_FFFF),
            reconcile_in_flight: AtomicBool::new(false),
            shadow_last_log_us: Mutex::new(HashMap::new()),
            carry,
        })
    }

    fn load_external_vol_ledger(&self) -> Option<HashMap<VenueId, f64>> {
        let path = self.cfg.general.vol_ledger_path.as_deref()?;
        let raw = std::fs::read_to_string(path).ok()?;
        let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
        let venues_obj = val.get("venues")?.as_object()?;
        let mut out = HashMap::new();
        for (slug, entry) in venues_obj {
            let cashflow = entry
                .get("net_cashflow_usd")
                .and_then(|v| v.as_f64())
                .filter(|v| v.is_finite())
                .unwrap_or(0.0);
            let vid = match slug.as_str() {
                "arcus" => Some(VenueId::Arcus),
                "lighter-main" | "lighter" => Some(VenueId::LighterMain),
                "lighter-rh" | "lighter_rh" => Some(VenueId::LighterRh),
                "popdex" => Some(VenueId::PopDex),
                "bulk" => Some(VenueId::Bulk),
                "backpack" => Some(VenueId::Backpack),
                "ondo" => Some(VenueId::Ondo),
                "hl-main" => Some(VenueId::HlMain),
                "entropy-io" => Some(VenueId::EntropyIo),
                "hl-xyz" => Some(VenueId::HlXyz),
                _ => None,
            };
            if let Some(v) = vid {
                out.insert(v, cashflow);
            }
        }
        Some(out)
    }

    fn tracked_symbols(&self) -> Vec<String> {
        let mut set: HashSet<String> = self.sym_map.keys().cloned().collect();
        if self.cfg.carry.enabled {
            let rm = self.risk.lock();
            for c in &self.cfg.carry.candidates {
                if !rm.is_ignored(&c.symbol) {
                    set.insert(c.symbol.clone());
                }
            }
        }
        let mut out: Vec<String> = set.into_iter().collect();
        out.sort();
        out
    }

    fn is_mode_b_maker_venue(&self, vid: VenueId) -> bool {
        self.sym_map
            .values()
            .any(|sc| sc.maker_venues.contains(&vid))
    }

    fn is_mode_b_primary_hedge_venue(&self, vid: VenueId) -> bool {
        self.sym_map.values().any(|sc| sc.primary_hedge == vid)
    }

    fn is_carry_active_symbol(&self, symbol: &str) -> bool {
        self.carry
            .as_ref()
            .map(|c| c.is_active_symbol(symbol))
            .unwrap_or(false)
    }

    fn hedge_lock(&self, symbol: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.hedge_locks
            .lock()
            .entry(symbol.to_string())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn next_cloid(&self, venue: VenueId) -> String {
        let id = self.cloid_seq.fetch_add(1, Ordering::Relaxed) + 1;
        match venue {
            VenueId::EntropyIo | VenueId::HlMain | VenueId::HlXyz => format!("0x{:032x}", id),
            _ => format!("arb-{id}"),
        }
    }

    /// Pre-snapshot hedge mid prices under a single short `books.read()` scope so callers
    /// (`housekeep_fast`, `check_global_breakers`, `step_markouts`) NEVER acquire `books.read()`
    /// while holding `risk.lock()` or `telemetry` locks (prevents 3-way AB-BA deadlock with WS writers!).
    fn snapshot_hedge_mids(&self, symbols: &[String]) -> HashMap<String, f64> {
        let books = self.books.read();
        let mut mids = HashMap::with_capacity(symbols.len().max(self.sym_map.len()));
        for sym in symbols {
            if let Some(sc) = self.sym_map.get(sym) {
                if let Some(b) = books
                    .get(&(sc.primary_hedge, sym.clone()))
                    .and_then(|b| b.bbo())
                {
                    mids.insert(sym.clone(), b.mid);
                    continue;
                }
            }
            for v in [
                VenueId::HlMain,
                VenueId::LighterMain,
                VenueId::LighterRh,
                VenueId::Arcus,
                VenueId::EntropyIo,
                VenueId::HlXyz,
                VenueId::PopDex,
                VenueId::Bulk,
                VenueId::Backpack,
                VenueId::Ondo,
            ] {
                if let Some(b) = books.get(&(v, sym.clone())).and_then(|b| b.bbo()) {
                    mids.insert(sym.clone(), b.mid);
                    break;
                }
            }
        }
        mids
    }

    fn lookup_hedge_mid(&self, symbol: &str) -> Option<f64> {
        let books = self.books.read();
        if let Some(sc) = self.sym_map.get(symbol) {
            if let Some(b) = books
                .get(&(sc.primary_hedge, symbol.to_string()))
                .and_then(|b| b.bbo())
            {
                return Some(b.mid);
            }
        }
        for v in [
            VenueId::HlMain,
            VenueId::LighterMain,
            VenueId::LighterRh,
            VenueId::Arcus,
            VenueId::EntropyIo,
            VenueId::HlXyz,
            VenueId::PopDex,
            VenueId::Bulk,
            VenueId::Backpack,
            VenueId::Ondo,
        ] {
            if let Some(b) = books.get(&(v, symbol.to_string())).and_then(|b| b.bbo()) {
                return Some(b.mid);
            }
        }
        None
    }

    /// Initial account sync + cancel any stale leftover quotes before trading starts.
    pub async fn preflight_sync(&self) -> anyhow::Result<()> {
        let tracked = self.tracked_symbols();
        if !self.shadow_mode {
            // Cancel any leftover open orders ONLY on active Mode B maker venues before booting
            for (&vid, adp) in &self.adapters {
                if adp.supports_maker() && self.is_mode_b_maker_venue(vid) {
                    if let Err(e) = adp.cancel_all(None).await {
                        warn!("[engine] startup cancel_all on {} warning: {}", vid, e);
                    }
                }
            }
        }
        self.reconcile_once(&tracked).await;
        let (tot, delta) = {
            let rm = self.risk.lock();
            (rm.total_equity_usd(), rm.total_pnl_delta_usd())
        };
        info!(
            "[engine] preflight sync complete | mode={} | symbols={:?} | total_equity=${:.4} (delta=${:+.4})",
            if self.shadow_mode { "SHADOW" } else { "LIVE" },
            tracked,
            tot,
            delta
        );
        self.telemetry.notify_telegram_key(
            "arb.startup",
            format!(
                "[perp-arb-rs] started ({}) symbols={:?} equity=${:.2}",
                if self.shadow_mode { "SHADOW" } else { "LIVE" },
                tracked,
                tot
            ),
        );
        Ok(())
    }

    /// Main event-driven loop — zero 500ms polling on market data or fills!
    pub async fn run(
        self: Arc<Self>,
        mut market_rx: mpsc::UnboundedReceiver<MarketEvent>,
        mut private_rx: mpsc::UnboundedReceiver<PrivateEvent>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let tracked = self.tracked_symbols();

        // Spawn Mode A 24/7 Funding Carry Allocator in background (never blocks Mode B hot loop!)
        if let Some(carry) = &self.carry {
            info!(
                "[engine] spawning Mode A FundingCarryEngine (interval={}s max_cr={} max_eq={} notional=${:.0} maker_exec={})",
                self.cfg.carry.rebalance_interval_sec,
                self.cfg.carry.max_active_positions,
                self.cfg.carry.max_equity_positions,
                self.cfg.carry.position_notional_usd,
                self.cfg.carry.maker_exec_enabled
            );
            carry.spawn(shutdown.clone());
        }

        // Independent OS-thread watchdog: if the Tokio main event loop ever stalls for >=180s,
        // exit with code 1 so systemd (`Restart=on-failure`) auto-recovers in 10s instead of hanging!
        let heartbeat_us = Arc::new(std::sync::atomic::AtomicI64::new(now_us()));
        let watchdog_stop = Arc::new(AtomicBool::new(false));
        {
            let hb = Arc::clone(&heartbeat_us);
            let stop = Arc::clone(&watchdog_stop);
            let _ = std::thread::Builder::new()
                .name("arb-watchdog".into())
                .spawn(move || {
                    while !stop.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_secs(15));
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                        let age_s = (now_us() - hb.load(Ordering::Acquire)).max(0) / 1_000_000;
                        if age_s >= 180 {
                            eprintln!(
                                "[WATCHDOG] FATAL: ArbEngine event loop stalled for {}s (>= 180s) — exiting(1) for systemd auto-recovery!",
                                age_s
                            );
                            std::process::exit(1);
                        }
                    }
                });
        }

        // Background timers: reconcile (15s), markout/heartbeat/dust (250ms), status log (30s)
        let mut reconcile_iv =
            tokio::time::interval(Duration::from_secs(self.cfg.general.reconcile_sec.max(5)));
        reconcile_iv.tick().await;
        let mut fast_housekeep_iv = tokio::time::interval(Duration::from_millis(250));
        fast_housekeep_iv.tick().await;
        let mut status_iv = tokio::time::interval(Duration::from_secs(30));
        status_iv.tick().await;

        loop {
            tokio::select! {
                biased;

                // 1. Highest priority: shutdown signal
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        info!("[engine] shutdown requested — canceling all resting quotes");
                        break;
                    }
                }

                // 2. Private fills & order updates (0ms hedge latency!)
                Some(pev) = private_rx.recv() => {
                    self.handle_private_event(pev).await;
                }

                // 3. Public market ticks (instant event-driven requote & toxic defense!)
                Some(mev) = market_rx.recv() => {
                    self.handle_market_event(mev).await;
                }

                // 4. 250ms housekeeping: markouts, dust flush, stuck OMS expiry, quote aging
                _ = fast_housekeep_iv.tick() => {
                    heartbeat_us.store(now_us(), Ordering::Release);
                    self.housekeep_fast(&tracked).await;
                }

                // 5. Periodic chain reconciliation & equity snapshot (spawned off hot loop so fills & toxic pulls NEVER stall!)
                _ = reconcile_iv.tick() => {
                    if self
                        .reconcile_in_flight
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        let eng = Arc::clone(&self);
                        let syms = tracked.clone();
                        tokio::spawn(async move {
                            eng.reconcile_once(&syms).await;
                            eng.reconcile_in_flight.store(false, Ordering::Release);
                        });
                    }
                }

                // 6. Periodic concise status line
                _ = status_iv.tick() => {
                    heartbeat_us.store(now_us(), Ordering::Release);
                    self.log_status(&tracked);
                }
            }
        }
        watchdog_stop.store(true, Ordering::Release);

        // Graceful shutdown: lock out new quotes, cancel all resting orders, wait 600ms
        // for any in-flight spawned place/modify RPC to land, then cancel_all a second time!
        self.risk.lock().global_halted = true;
        if !self.shadow_mode {
            self.emergency_cancel_all_makers("shutdown_pass1").await;
            tokio::time::sleep(Duration::from_millis(600)).await;
            self.emergency_cancel_all_makers("shutdown_pass2").await;
        }
        self.reconcile_once(&tracked).await;
        self.log_status(&tracked);
    }

    async fn handle_market_event(self: &Arc<Self>, ev: MarketEvent) {
        match ev {
            MarketEvent::StreamDown(vid) => {
                if vid == VenueId::BinanceF {
                    warn!("[engine] LEADER STREAM DOWN on {} — clearing stale leader alpha", vid);
                    self.toxic_state.lock().clear();
                    return;
                }
                if vid == VenueId::HlMain {
                    warn!("[engine] HL-MAIN STREAM DOWN — setting HL-Main venue circuit & clearing leader alpha");
                    self.risk.lock().set_venue_circuit(vid, true);
                    self.toxic_state.lock().clear();
                    return;
                }
                warn!("[engine] PUBLIC STREAM DOWN on {} — activating Level-3 protection", vid);
                self.risk.lock().set_venue_circuit(vid, true);
                if !self.shadow_mode {
                    if self.is_mode_b_primary_hedge_venue(vid) {
                        self.emergency_cancel_all_makers(&format!("{}_stream_down", vid)).await;
                    } else if let Some(adp) = self.adapters.get(&vid) {
                        if adp.supports_maker() && self.is_mode_b_maker_venue(vid) {
                            let _ = adp.cancel_all(None).await;
                            self.oms.lock().clear_venue(vid);
                        }
                    }
                }
            }
            MarketEvent::StreamUp(vid) => {
                info!("[engine] public stream up on {}", vid);
                self.risk.lock().set_venue_circuit(vid, false);
            }
            MarketEvent::Funding(f) => {
                self.funding_hourly
                    .lock()
                    .insert((f.venue, f.symbol), f.hourly_rate);
            }
            MarketEvent::Trade { .. } => {}
            MarketEvent::BookUpdated {
                venue,
                symbol,
                recv_ts_us,
            } => {
                let Some(sc) = self.sym_map.get(&symbol).cloned() else {
                    return;
                };

                // A. Lead-Lag toxic jump & hard-pull detection:
                //    - Crypto: driven by dedicated fastest Leader (Binance Futures 5.6ms WS)
                //    - US Equities (no Binance leader): cross-venue mutual guard across Arcus, Entropy & Lighter-RH!
                if sc.leader_venue == Some(venue) {
                    let bbo = self
                        .books
                        .read()
                        .get(&(venue, symbol.clone()))
                        .and_then(|b| b.bbo());
                    if let Some(bbo) = bbo {
                        let sig = {
                            let mut guards = self.toxic_guards.lock();
                            let hl_ms = self.cfg.maker.leader_alpha_halflife_ms;
                            let g = guards
                                .entry((venue, symbol.clone()))
                                .or_insert_with(|| LeaderToxicGuard::new(250, hl_ms));
                            g.update_and_eval(
                                &bbo,
                                recv_ts_us,
                                self.cfg.maker.toxic_jump_bps,
                                self.cfg.maker.toxic_widen_bps,
                            )
                        };
                        {
                            let mut ts_map = self.toxic_state.lock();
                            let st = ts_map.entry(symbol.clone()).or_default();
                            st.widen_bid_bps = sig.widen_bid_bps;
                            st.widen_ask_bps = sig.widen_ask_bps;
                            st.alpha_bps = sig.alpha_bps;
                            st.widen_updated_us = recv_ts_us;
                            if sig.pull_bid {
                                st.pull_bid_until_us =
                                    st.pull_bid_until_us.max(recv_ts_us + 1_500_000);
                            }
                            if sig.pull_ask {
                                st.pull_ask_until_us =
                                    st.pull_ask_until_us.max(recv_ts_us + 1_500_000);
                            }
                        }
                        if sig.widen_bid_bps > 0.0
                            || sig.widen_ask_bps > 0.0
                            || sig.pull_bid
                            || sig.pull_ask
                        {
                            self.telemetry
                                .counters
                                .toxic_defenses
                                .fetch_add(1, Ordering::Relaxed);
                        }
                    }
                } else if sc.asset_class == AssetClass::UsEquity
                    && sc.leader_venue.is_none()
                    && (sc.maker_venues.contains(&venue) || venue == sc.primary_hedge)
                {
                    let bbo = self
                        .books
                        .read()
                        .get(&(venue, symbol.clone()))
                        .and_then(|b| b.bbo());
                    if let Some(bbo) = bbo {
                        // Use pure mid (ofi=0) for US equity cross-venue guard so wide-spread L1 size
                        // flickers never cause false pulls, while true >=4bp mid jumps hard-pull in 0ms!
                        let mid_bbo = BboSnapshot {
                            microprice: bbo.mid,
                            ofi: 0.0,
                            ..bbo
                        };
                        let eq_jump_bps = (self.cfg.maker.equity_jump_pull_bps * 0.5).max(1.5);
                        let sig = {
                            let mut guards = self.toxic_guards.lock();
                            let hl_ms = self.cfg.maker.leader_alpha_halflife_ms;
                            let g = guards
                                .entry((venue, symbol.clone()))
                                .or_insert_with(|| LeaderToxicGuard::new(250, hl_ms));
                            g.update_and_eval(
                                &mid_bbo,
                                recv_ts_us,
                                eq_jump_bps,
                                self.cfg.maker.toxic_widen_bps,
                            )
                        };
                        if sig.widen_bid_bps > 0.0
                            || sig.widen_ask_bps > 0.0
                            || sig.pull_bid
                            || sig.pull_ask
                        {
                            let newly_pulled = {
                                let mut ts_map = self.toxic_state.lock();
                                let st = ts_map.entry(symbol.clone()).or_default();
                                if recv_ts_us - st.widen_updated_us > 1_500_000 {
                                    st.widen_bid_bps = 0.0;
                                    st.widen_ask_bps = 0.0;
                                    st.alpha_bps = 0.0;
                                }
                                let edge = (sig.pull_bid && recv_ts_us >= st.pull_bid_until_us)
                                    || (sig.pull_ask && recv_ts_us >= st.pull_ask_until_us);
                                st.widen_bid_bps = st.widen_bid_bps.max(sig.widen_bid_bps);
                                st.widen_ask_bps = st.widen_ask_bps.max(sig.widen_ask_bps);
                                if sig.alpha_bps.abs() > st.alpha_bps.abs() {
                                    st.alpha_bps = sig.alpha_bps;
                                }
                                st.widen_updated_us = recv_ts_us;
                                if sig.pull_bid {
                                    st.pull_bid_until_us =
                                        st.pull_bid_until_us.max(recv_ts_us + 3_000_000);
                                }
                                if sig.pull_ask {
                                    st.pull_ask_until_us =
                                        st.pull_ask_until_us.max(recv_ts_us + 3_000_000);
                                }
                                edge
                            };
                            self.telemetry
                                .counters
                                .toxic_defenses
                                .fetch_add(1, Ordering::Relaxed);
                            if newly_pulled {
                                info!(
                                    "[EQUITY-PULL] {} triggered by {} (pull_bid={} pull_ask={} alpha={:+.1}bp)",
                                    symbol, venue, sig.pull_bid, sig.pull_ask, sig.alpha_bps
                                );
                            }
                        }
                    }
                }

                // B. Update DualEwmaBasis & cross-sectional USDG FX tracker
                self.update_basis_trackers(&sc, recv_ts_us);

                // C. Event-driven quote evaluation on this symbol
                self.evaluate_symbol_quotes(&sc, recv_ts_us).await;
            }
        }
    }

    fn update_basis_trackers(&self, sc: &SymbolConfig, ts_us: i64) {
        let (hb_mid, maker_mids): (f64, Vec<(VenueId, f64)>) = {
            let books = self.books.read();
            let Some(hb) = books
                .get(&(sc.primary_hedge, sc.symbol.clone()))
                .and_then(|b| b.bbo())
            else {
                return;
            };
            let mm = sc
                .maker_venues
                .iter()
                .filter_map(|&mv| {
                    books
                        .get(&(mv, sc.symbol.clone()))
                        .and_then(|b| b.bbo())
                        .map(|mb| (mv, mb.mid))
                })
                .collect();
            (hb.mid, mm)
        };

        for (mv, mb_mid) in maker_mids {
            let obs_bps = (mb_mid / hb_mid - 1.0) * 1e4;
            {
                let mut bmap = self.basis.lock();
                let tracker = bmap
                    .entry((mv, sc.primary_hedge, sc.symbol.clone()))
                    .or_insert_with(|| {
                        DualEwmaBasis::new(
                            self.cfg.maker.fast_basis_halflife_sec,
                            self.cfg.maker.slow_basis_halflife_sec,
                        )
                    });
                tracker.update(obs_bps, ts_us);
            }
            if sc.primary_hedge.is_usdg() && !mv.is_usdg() {
                let mut ut = self.usdg_tracker.lock();
                ut.update_symbol(&sc.symbol, mb_mid, hb_mid);
                self.telemetry
                    .set_gauge("arb_implied_usdc_over_usdg_bps", ut.implied_usdc_over_usdg_bps);
            }
        }
    }

    async fn handle_private_event(self: &Arc<Self>, ev: PrivateEvent) {
        match ev {
            PrivateEvent::StreamDown(vid) => {
                warn!("[engine] PRIVATE STREAM DOWN on {} — Level-3 emergency cancel!", vid);
                self.risk.lock().set_venue_circuit(vid, true);
                if !self.shadow_mode {
                    if self.is_mode_b_primary_hedge_venue(vid) {
                        self.emergency_cancel_all_makers(&format!("{}_private_down", vid)).await;
                    } else if let Some(adp) = self.adapters.get(&vid) {
                        if adp.supports_maker() && self.is_mode_b_maker_venue(vid) {
                            let _ = adp.cancel_all(None).await;
                            self.oms.lock().clear_venue(vid);
                        }
                    }
                }
            }
            PrivateEvent::StreamReady(vid) => {
                info!("[engine] private stream ready on {}", vid);
                self.risk.lock().set_venue_circuit(vid, false);
            }
            PrivateEvent::OrderUpdate(u) => {
                if let Some(carry) = &self.carry {
                    carry.on_order_update(&u);
                }
                self.oms.lock().on_order_update(
                    u.venue,
                    &u.symbol,
                    u.side,
                    &u.order_id,
                    &u.client_order_id,
                    u.status,
                    u.orig_qty,
                    u.filled_qty,
                );
            }
            PrivateEvent::Fill(fill) => {
                if self.risk.lock().is_ignored_on_venue(fill.venue, &fill.symbol) {
                    return;
                }
                info!(
                    "[FILL] {} {} {} qty={:.6} px={:.6} maker={} tid={}",
                    fill.venue, fill.symbol, fill.side, fill.qty_delta, fill.price, fill.is_maker, fill.trade_id
                );
                // 1. Immediately update local inventory & OMS
                self.risk
                    .lock()
                    .apply_fill(fill.venue, &fill.symbol, fill.side, fill.qty_delta);
                self.oms.lock().on_fill(
                    fill.venue,
                    &fill.symbol,
                    fill.side,
                    &fill.order_id,
                    fill.qty_delta,
                );

                // 1b. Route fills belonging to an in-flight Mode A Carry Maker order in 0ms
                //     and stop immediately so Mode B NEVER double-hedges a Carry fill!
                if let Some(carry) = &self.carry {
                    if carry.on_fill(&fill) {
                        return;
                    }
                }

                // 2. If this was a Maker fill on a configured maker venue -> 0ms immediate hedge!
                if let Some(sc) = self.sym_map.get(&fill.symbol).cloned() {
                    if sc.maker_venues.contains(&fill.venue)
                        && fill.is_maker
                        && !self.shadow_mode
                        && !self.is_carry_active_symbol(&fill.symbol)
                    {
                        self.last_fill_side_us.lock().insert(
                            (fill.venue, fill.symbol.clone(), fill.side),
                            fill.recv_ts_us,
                        );
                        self.telemetry
                            .counters
                            .maker_fills
                            .fetch_add(1, Ordering::Relaxed);
                        if let Some(hmid) = self.lookup_hedge_mid(&fill.symbol) {
                            self.telemetry.register_markout(
                                fill.symbol.clone(),
                                fill.venue,
                                fill.side,
                                fill.qty_delta,
                                fill.price,
                                hmid,
                            );
                        }
                        // Spawn hedge immediately so event loop never blocks while hedging!
                        let eng = Arc::clone(self);
                        tokio::spawn(async move {
                            eng.hedge_maker_fill(sc, fill).await;
                        });
                    }
                }
            }
        }
    }

    /// 0ms immediate hedge execution for a Maker fill, with triangle self-netting & fallback routing.
    async fn hedge_maker_fill(&self, sc: SymbolConfig, fill: FillEvent) {
        let lock = self.hedge_lock(&sc.symbol);
        let _guard = lock.lock().await;

        // Signed hedge target: maker BUY (+q) needs hedge SELL (-q), maker SELL (-q) needs hedge BUY (+q)
        let incoming_hedge_signed = -fill.qty_delta * fill.side.sign();

        // Check triangle net delta! If Arcus + Entropy fills already neutralized each other,
        // we only need to hedge the ACTUAL remaining net delta across all 3 venues!
        let current_net = self.risk.lock().net_delta(&sc.symbol);
        let desired_signed = if current_net.abs() < 1e-12 {
            // Already neutralized by triangle inventory! Clear any stale dust so housekeep_fast stops retrying.
            self.dust.lock().remove(&sc.symbol);
            info!(
                "[TRIANGLE-NET] {} maker fill on {} self-neutralized across USDC venues (net_delta=0)!",
                sc.symbol, fill.venue
            );
            return;
        } else {
            // Hedge towards net zero, bounded by incoming + accumulated dust
            let mut dmap = self.dust.lock();
            let d = dmap.entry(sc.symbol.clone()).or_default();
            let prev_signed = d.signed_qty;
            d.signed_qty += incoming_hedge_signed;
            if d.first_ts_us == 0 {
                d.first_ts_us = fill.recv_ts_us;
            }
            if prev_signed.abs() > 1e-12
                && incoming_hedge_signed.abs() > 1e-12
                && prev_signed.signum() != incoming_hedge_signed.signum()
            {
                // Opposite-side fill netted out old small dust: attribute remaining hedge to the incoming fill price!
                d.weighted_px_num = fill.qty_delta * fill.price;
                d.weighted_px_den = fill.qty_delta;
                d.maker_fee_usd = fill.fee_usd;
            } else {
                d.weighted_px_num += fill.qty_delta * fill.price;
                d.weighted_px_den += fill.qty_delta;
                d.maker_fee_usd += fill.fee_usd;
            }
            d.last_maker_venue = Some(fill.venue);
            // Clamp to actual net_delta direction so we never over-hedge
            let target = if d.signed_qty.signum() == (-current_net).signum() {
                d.signed_qty.abs().min(current_net.abs()) * (-current_net).signum()
            } else {
                -current_net
            };
            target
        };

        // Pick hedge venue: primary (Lighter-RH 0bp), fallback (Entropy hl:io) if primary circuit open / rate limited
        let hedge_venue = self.select_hedge_venue(&sc);
        let Some(adp) = self.adapters.get(&hedge_venue).cloned() else {
            error!("[HEDGE] adapter missing for {}", hedge_venue);
            return;
        };
        let Some(hspec) = self.specs.read().get(&(hedge_venue, sc.symbol.clone())).cloned() else {
            error!("[HEDGE] spec missing for {} {}", hedge_venue, sc.symbol);
            return;
        };
        let hedge_side = if desired_signed > 0.0 { Side::Buy } else { Side::Sell };
        let hedge_bbo = self
            .books
            .read()
            .get(&(hedge_venue, sc.symbol.clone()))
            .and_then(|b| b.bbo());
        let Some(hbbo) = hedge_bbo else {
            warn!("[HEDGE] {} book blind on {} — keeping delta parked in dust", sc.symbol, hedge_venue);
            return;
        };
        let ref_px = match hedge_side {
            Side::Buy => hbbo.ask_px,
            Side::Sell => hbbo.bid_px,
        };
        let slip = self.cfg.maker.hedge_slippage_bps / 1e4;
        let limit_px = match hedge_side {
            Side::Buy => hspec.round_price(ref_px * (1.0 + slip), true),
            Side::Sell => hspec.round_price(ref_px * (1.0 - slip), false),
        };
        let qty = hspec.floor_qty(desired_signed.abs());
        if qty < hspec.min_base || qty * limit_px < hspec.min_notional {
            debug!(
                "[HEDGE] {} delta {:.6} (${:.2}) below min_notional ${:.2} — parked as dust",
                sc.symbol,
                desired_signed,
                qty * limit_px,
                hspec.min_notional
            );
            return;
        }

        // Drain dust accumulator for this hedge attempt
        let (maker_avg_px, maker_fee_usd, maker_venue) = {
            let mut dmap = self.dust.lock();
            let d = dmap.entry(sc.symbol.clone()).or_default();
            let avg = if d.weighted_px_den > 0.0 {
                d.weighted_px_num / d.weighted_px_den
            } else {
                fill.price
            };
            let mf = d.maker_fee_usd;
            let mv = d.last_maker_venue.unwrap_or(fill.venue);
            d.signed_qty = 0.0;
            d.first_ts_us = 0;
            d.retry_after_us = 0;
            d.weighted_px_num = 0.0;
            d.weighted_px_den = 0.0;
            d.maker_fee_usd = 0.0;
            (avg, mf, mv)
        };

        // Determine if hedge is reduce-only on hedge venue
        let cur_h_pos = self.risk.lock().position(hedge_venue, &sc.symbol);
        let reduce_only = match hedge_side {
            Side::Buy => cur_h_pos < -qty + 1e-12,
            Side::Sell => cur_h_pos > qty - 1e-12,
        };

        self.telemetry
            .counters
            .hedge_sends
            .fetch_add(1, Ordering::Relaxed);
        let cloid = self.next_cloid(hedge_venue);
        let outcome = adp
            .send_taker_ioc(TakerOrderReq {
                symbol: sc.symbol.clone(),
                side: hedge_side,
                qty,
                limit_px,
                reduce_only,
                client_order_id: cloid,
                is_hedge_priority: true,
            })
            .await;

        let ok = outcome.filled_qty > 1e-12 && !outcome.unresolved;
        if outcome.filled_qty > 1e-12 {
            self.risk
                .lock()
                .apply_fill(hedge_venue, &sc.symbol, hedge_side, outcome.filled_qty);
        }

        // Re-park any CONFIRMED unfilled remainder into dust with exponential retry backoff.
        // Never re-park an `unresolved` (settle timeout) order — chain reconcile will verify
        // whether it actually filled on the exchange, preventing duplicate over-hedging!
        let unfilled = (qty - outcome.filled_qty).max(0.0);
        if outcome.unresolved {
            warn!(
                "[HEDGE-UNRESOLVED] {} {} {:.6} on {} timed out awaiting settlement — deferring to chain reconcile (no blind retry)",
                sc.symbol, hedge_side, qty, hedge_venue
            );
        } else if unfilled > 1e-12 {
            let now = now_us();
            let mut dmap = self.dust.lock();
            let d = dmap.entry(sc.symbol.clone()).or_default();
            d.signed_qty += unfilled * hedge_side.sign();
            if d.first_ts_us == 0 {
                d.first_ts_us = now;
            }
            if !ok {
                d.fail_streak = (d.fail_streak + 1).min(5);
                let is_auth_err = outcome
                    .err
                    .as_deref()
                    .map(|e| {
                        let lo = e.to_ascii_lowercase();
                        lo.contains("does not exist")
                            || lo.contains("unauthorized")
                            || lo.contains("invalid signature")
                    })
                    .unwrap_or(false);
                let backoff_us = if is_auth_err {
                    300_000_000i64 // 5 min backoff on expired/unauthorized API wallet
                } else {
                    3_000_000i64 * (1i64 << d.fail_streak.min(4))
                };
                d.retry_after_us = now + backoff_us;
            } else {
                d.fail_streak = 0;
                d.retry_after_us = 0;
            }
        } else if ok {
            let mut dmap = self.dust.lock();
            if let Some(d) = dmap.get_mut(&sc.symbol) {
                d.fail_streak = 0;
                d.retry_after_us = 0;
            }
        }

        let paused = self.risk.lock().record_hedge_result(&sc.symbol, ok);
        if ok {
            self.telemetry.counters.hedge_ok.fetch_add(1, Ordering::Relaxed);
        } else {
            self.telemetry.counters.hedge_fail.fetch_add(1, Ordering::Relaxed);
            error!(
                "[HEDGE-FAIL] {} {} on {} qty={:.6} filled={:.6} err={:?}",
                sc.symbol, hedge_side, hedge_venue, qty, outcome.filled_qty, outcome.err
            );
            if paused {
                warn!(
                    "[LEVEL-2] {} paused for {}s after repeated hedge failures — canceling quotes",
                    sc.symbol, self.cfg.risk.symbol_cooldown_sec
                );
                self.cancel_symbol_quotes(&sc).await;
                self.telemetry.notify_telegram_key(
                    "arb.risk_breaker",
                    format!(
                        "[LEVEL-2 PAUSE] {} repeated hedge failures on {}: {:?}",
                        sc.symbol, hedge_venue, outcome.err
                    ),
                );
            }
        }

        // Latency breakdown & edge attribution
        let recv_to_send_ms = (outcome.send_ts_us - fill.recv_ts_us).max(0) as f64 / 1000.0;
        let to_ack_ms = (outcome.ack_ts_us - fill.recv_ts_us).max(0) as f64 / 1000.0;
        let to_done_ms = (outcome.fill_ts_us - fill.recv_ts_us).max(0) as f64 / 1000.0;
        let hedge_fee_usd = outcome.filled_qty
            * outcome.avg_px.unwrap_or(limit_px)
            * (hspec.taker_fee_bps / 1e4);
        let (gross_bps, net_bps) = match outcome.avg_px {
            Some(hpx) if maker_avg_px > 0.0 && outcome.filled_qty > 0.0 => {
                // If hedge was SELL (we bought maker): edge = hpx / maker_px - 1
                // If hedge was BUY  (we sold maker):   edge = maker_px / hpx - 1
                let ratio = match hedge_side {
                    Side::Sell => hpx / maker_avg_px,
                    Side::Buy => maker_avg_px / hpx,
                };
                let gross = (ratio - 1.0) * 1e4;
                let total_fee_bps = (maker_fee_usd + hedge_fee_usd) / (outcome.filled_qty * hpx) * 1e4;
                (Some(gross), Some(gross - total_fee_bps))
            }
            _ => (None, None),
        };

        if ok {
            if let Some(hpx) = outcome.avg_px {
                let maker_signed_qty = -hedge_side.sign() * outcome.filled_qty;
                let updated_eb = self.entry_basis.lock().record_hedged_fill(
                    maker_venue,
                    &sc.symbol,
                    maker_signed_qty,
                    maker_avg_px,
                    hpx,
                );
                debug!(
                    "[ENTRY-BASIS] {} {} lot updated (delta={:+.6} -> avg_eb={:?}bp)",
                    maker_venue,
                    sc.symbol,
                    maker_signed_qty,
                    updated_eb.map(|x| (x * 100.0).round() / 100.0)
                );
            }
        }

        info!(
            "[HEDGE-DONE] {} {} {:.6} on {} @ {:?} | gross={:?}bp net={:?}bp | f2s={:.1}ms f2h={:.1}ms ok={}",
            sc.symbol,
            hedge_side,
            outcome.filled_qty,
            hedge_venue,
            outcome.avg_px,
            gross_bps.map(|x| (x * 100.0).round() / 100.0),
            net_bps.map(|x| (x * 100.0).round() / 100.0),
            recv_to_send_ms,
            to_done_ms,
            ok
        );

        // Skip flooding trades.jsonl / ledger with repeated 0-fill synthetic dust-retry failures
        // (e.g. expired API wallet), while always recording genuine maker fills and successful hedges.
        if ok || fill.qty_delta > 1e-12 {
            self.telemetry.record_trade(TradeLogRecord {
                ts_us: now_us(),
                symbol: sc.symbol.clone(),
                maker_venue,
                hedge_venue,
                maker_side: fill.side,
                hedge_side,
                qty: outcome.filled_qty,
                maker_px: maker_avg_px,
                hedge_px: outcome.avg_px,
                maker_fee_usd,
                hedge_fee_usd,
                gross_edge_bps: gross_bps,
                net_edge_bps: net_bps,
                fill_recv_to_hedge_send_ms: recv_to_send_ms,
                fill_to_hedge_ack_ms: to_ack_ms,
                fill_to_hedge_done_ms: to_done_ms,
                hedge_ok: ok,
                hedge_err: outcome.err,
                realized_pnl_usd: None,
                realized_funding_usd: None,
                realized_basis_net_usd: None,
            });
        }
    }

    fn select_hedge_venue(&self, sc: &SymbolConfig) -> VenueId {
        let primary = sc.primary_hedge;
        if let Some(adp) = self.adapters.get(&primary) {
            if adp.is_ready_to_trade()
                && !self.risk.lock().is_venue_circuit_open(primary)
                && adp.rate_limit_remaining() > 0
            {
                return primary;
            }
        }
        if let Some(fb) = sc.fallback_hedge {
            if let Some(adp) = self.adapters.get(&fb) {
                if adp.is_ready_to_trade() && !self.risk.lock().is_venue_circuit_open(fb) {
                    warn!(
                        "[HEDGE-ROUTE] {} falling back from {} to {}",
                        sc.symbol, primary, fb
                    );
                    return fb;
                }
            }
        }
        primary
    }

    async fn evaluate_symbol_quotes(self: &Arc<Self>, sc: &SymbolConfig, now: i64) {
        if self.risk.lock().global_halted {
            return;
        }
        // Strict Mode A / Mode B isolation: if Mode A Carry currently owns this symbol,
        // Mode B must NEVER place or modify maker quotes on it.
        if self.is_carry_active_symbol(&sc.symbol) {
            if !self.shadow_mode {
                for &mv in &sc.maker_venues {
                    if let Some(madp) = self.adapters.get(&mv).cloned() {
                        if madp.supports_maker() {
                            for side in [Side::Buy, Side::Sell] {
                                self.reconcile_quote_slot(&madp, mv, &sc.symbol, side, None, 0.0, false, false, now).await;
                            }
                        }
                    }
                }
            }
            return;
        }
        let hedge_venue = sc.primary_hedge;
        let stale_ms = self.cfg.general.book_stale_ms;
        let hedge_bbo = {
            let books = self.books.read();
            books
                .get(&(hedge_venue, sc.symbol.clone()))
                .filter(|b| b.is_fresh(stale_ms))
                .and_then(|b| b.bbo())
        };
        let hedge_spec = self.specs.read().get(&(hedge_venue, sc.symbol.clone())).cloned();
        let (Some(hbbo), Some(hspec)) = (hedge_bbo, hedge_spec) else {
            // Hedge book is blind/crossed/stale -> immediately pull all resting maker quotes on this symbol!
            if !self.shadow_mode {
                for &mv in &sc.maker_venues {
                    if let Some(madp) = self.adapters.get(&mv).cloned() {
                        if madp.supports_maker() {
                            for side in [Side::Buy, Side::Sell] {
                                self.reconcile_quote_slot(&madp, mv, &sc.symbol, side, None, 0.0, false, false, now).await;
                            }
                        }
                    }
                }
            }
            return;
        };

        let hedge_adp_ready = self
            .adapters
            .get(&hedge_venue)
            .map(|a| self.shadow_mode || a.is_ready_to_trade())
            .unwrap_or(false);
        let hedge_rpm_ok = self
            .adapters
            .get(&hedge_venue)
            .map(|a| a.rate_limit_hedge_ok())
            .unwrap_or(true);
        if !hedge_adp_ready {
            return;
        }

        // Decay leader toxic widen & signed alpha impulse; honor sticky 1.5s hard-pull storm cooldowns!
        let (toxic_widen, leader_alpha_bps, pull_bid, pull_ask) = {
            let ts_map = self.toxic_state.lock();
            match ts_map.get(&sc.symbol) {
                Some(st) => {
                    let age_us = (now - st.widen_updated_us).max(0);
                    let widen = if age_us <= 1_500_000 {
                        (st.widen_bid_bps, st.widen_ask_bps)
                    } else {
                        (0.0, 0.0)
                    };
                    let alpha = if age_us <= 1_500_000 && st.alpha_bps.abs() > 1e-6 {
                        let dt_ms = age_us as f64 / 1000.0;
                        let hl = self.cfg.maker.leader_alpha_halflife_ms.max(50.0);
                        st.alpha_bps * 0.5f64.powf(dt_ms / hl)
                    } else {
                        0.0
                    };
                    (
                        widen,
                        alpha,
                        now < st.pull_bid_until_us,
                        now < st.pull_ask_until_us,
                    )
                }
                None => ((0.0, 0.0), 0.0, false, false),
            }
        };

        // Enforce BOTH per-symbol AND portfolio-wide rolling 5s markout circuit breakers
        let sym_markout = self.telemetry.rolling_5s_markout(&sc.symbol);
        let global_markout = self.telemetry.rolling_5s_markout_global();
        let markout_stats = if global_markout.0 >= self.cfg.risk.markout_min_fills
            && global_markout.1 < self.cfg.risk.markout_halt_bps
        {
            global_markout
        } else {
            sym_markout
        };
        let markout_widen = self.telemetry.per_side_markout_widen(
            &sc.symbol,
            now,
            self.cfg.maker.markout_widen_scale,
            self.cfg.maker.markout_widen_cap_bps,
            self.cfg.maker.markout_idle_halflife_sec,
        );

        for &mv in &sc.maker_venues {
            let Some(madp) = self.adapters.get(&mv).cloned() else {
                continue;
            };
            if !self.shadow_mode && (!madp.supports_maker() || !madp.is_ready_to_trade()) {
                continue;
            }
            let maker_bbo = {
                let books = self.books.read();
                books
                    .get(&(mv, sc.symbol.clone()))
                    .filter(|b| b.is_fresh(stale_ms))
                    .and_then(|b| b.bbo())
            };
            let maker_spec = self.specs.read().get(&(mv, sc.symbol.clone())).cloned();
            let (Some(mbbo), Some(mspec)) = (maker_bbo, maker_spec) else {
                // Maker book is blind/crossed/stale -> immediately pull resting quotes on this venue/symbol!
                if !self.shadow_mode {
                    for side in [Side::Buy, Side::Sell] {
                        self.reconcile_quote_slot(&madp, mv, &sc.symbol, side, None, 0.0, false, false, now).await;
                    }
                }
                continue;
            };

            let basis_snap = self
                .basis
                .lock()
                .get(&(mv, hedge_venue, sc.symbol.clone()))
                .cloned()
                .unwrap_or_else(|| {
                    DualEwmaBasis::new(
                        self.cfg.maker.fast_basis_halflife_sec,
                        self.cfg.maker.slow_basis_halflife_sec,
                    )
                });
            // Warm-up guard in live mode: wait for >= 15 dual-book ticks so basis & spread stabilize
            if !self.shadow_mode && basis_snap.samples < 15 {
                continue;
            }

            let funding_diff_bps = {
                let fmap = self.funding_hourly.lock();
                match (
                    fmap.get(&(mv, sc.symbol.clone())),
                    fmap.get(&(hedge_venue, sc.symbol.clone())),
                ) {
                    (Some(&fm), Some(&fh)) => (fm - fh) * 1e4,
                    _ => 0.0,
                }
            };

            let (maker_pos, total_usdc_pos, allow_bid_open, allow_ask_open) = {
                let rm = self.risk.lock();
                let mp = rm.position(mv, &sc.symbol);
                // Sum ONLY configured maker venues (supports both triangle self-netting [Arcus, Entropy]
                // and Mode B [Arcus] -> Entropy hedge without canceling Arcus inventory against Entropy!)
                let tup: f64 = sc
                    .maker_venues
                    .iter()
                    .map(|&v| rm.position(v, &sc.symbol))
                    .sum();
                let b_ok = rm
                    .can_open_maker(
                        mv,
                        hedge_venue,
                        &sc.symbol,
                        Side::Buy,
                        mbbo.mid,
                        sc.quote_notional_usd,
                        sc.max_position_usd,
                        hedge_rpm_ok,
                        markout_stats,
                    )
                    .is_ok();
                let a_ok = rm
                    .can_open_maker(
                        mv,
                        hedge_venue,
                        &sc.symbol,
                        Side::Sell,
                        mbbo.mid,
                        sc.quote_notional_usd,
                        sc.max_position_usd,
                        hedge_rpm_ok,
                        markout_stats,
                    )
                    .is_ok();
                (mp, tup, b_ok, a_ok)
            };

            let usdg_fx_bps = if hedge_venue.is_usdg() && !mv.is_usdg() {
                self.usdg_tracker.lock().stable_usdg_fx_bps()
            } else {
                0.0
            };
            let entry_basis_bps = self.entry_basis.lock().get_for_pos(mv, &sc.symbol, maker_pos);

            let plan = compute_maker_quotes(
                &self.cfg.maker,
                sc.asset_class,
                &mspec,
                &hspec,
                &mbbo,
                &hbbo,
                &basis_snap,
                maker_pos,
                total_usdc_pos,
                sc.max_position_usd,
                sc.quote_notional_usd,
                sc.edge_bps,
                funding_diff_bps,
                toxic_widen,
                leader_alpha_bps,
                markout_widen,
                usdg_fx_bps,
                entry_basis_bps,
                sc.reduce_only,
                allow_bid_open,
                allow_ask_open,
            );

            if self.shadow_mode {
                self.telemetry
                    .counters
                    .shadow_quotes
                    .fetch_add(1, Ordering::Relaxed);
                let key = format!("{}:{}", mv, sc.symbol);
                let mut last_log = self.shadow_last_log_us.lock();
                let prev = *last_log.get(&key).unwrap_or(&0);
                if now - prev >= 10_000_000 {
                    last_log.insert(key, now);
                    info!(
                        "[SHADOW] {} {:5} | mkr={:.4}/{:.4} ({:.1}bp) hdg={:.4}/{:.4} ({:.1}bp) | basis={:+.2}bp std={:.2} | quote={:?} / {:?} toxic={:?}",
                        mv,
                        sc.symbol,
                        mbbo.bid_px,
                        mbbo.ask_px,
                        mbbo.spread_bps,
                        hbbo.bid_px,
                        hbbo.ask_px,
                        hbbo.spread_bps,
                        basis_snap.fast_bps,
                        basis_snap.stdev_bps(),
                        plan.bid_px,
                        plan.ask_px,
                        toxic_widen
                    );
                }
                continue;
            }

            // Live quote reconciliation for Bid & Ask (hard-pull cancels threatened side immediately!)
            let eff_bid_px = if pull_bid { None } else { plan.bid_px };
            let eff_ask_px = if pull_ask { None } else { plan.ask_px };
            for (side, target_px, target_qty, reduce_only, is_toxic_side) in [
                (
                    Side::Buy,
                    eff_bid_px,
                    plan.bid_qty,
                    plan.bid_reduce_only,
                    toxic_widen.0 > 0.0 || pull_bid || leader_alpha_bps < -1.0,
                ),
                (
                    Side::Sell,
                    eff_ask_px,
                    plan.ask_qty,
                    plan.ask_reduce_only,
                    toxic_widen.1 > 0.0 || pull_ask || leader_alpha_bps > 1.0,
                ),
            ] {
                self.reconcile_quote_slot(
                    &madp,
                    mv,
                    &sc.symbol,
                    side,
                    target_px,
                    target_qty,
                    reduce_only,
                    is_toxic_side,
                    now,
                )
                .await;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn reconcile_quote_slot(
        self: &Arc<Self>,
        adp: &Arc<dyn ExchangeAdapter>,
        venue: VenueId,
        symbol: &str,
        side: Side,
        target_px: Option<f64>,
        target_qty: f64,
        reduce_only: bool,
        is_toxic_urgent: bool,
        now: i64,
    ) {
        let key = QuoteSlotKey {
            venue,
            symbol: symbol.to_string(),
            side,
        };
        let state = self.oms.lock().get(&key);

        match (state, target_px) {
            // 1. In-flight transition: do not overlap requests on the same slot
            (
                SlotState::PendingPlace { .. }
                | SlotState::PendingModify { .. }
                | SlotState::PendingCancel { .. },
                _,
            ) => {}

            // 2. Currently Flat, and we want a quote -> Place ALO (respecting 1.5s post-fill, backoff & pacer)
            (SlotState::Flat, Some(px)) if target_qty > 0.0 => {
                if let Some(&(until_us, _)) = self.venue_backoff.lock().get(&venue) {
                    if now < until_us {
                        return;
                    }
                }
                if let Some(&last_ts) = self
                    .last_fill_side_us
                    .lock()
                    .get(&(venue, symbol.to_string(), side))
                {
                    if now - last_ts < 1_500_000 {
                        return;
                    }
                }
                if !adp.try_acquire_maker_slot(false) {
                    return;
                }
                let cloid = self.next_cloid(venue);
                self.oms.lock().set(
                    key.clone(),
                    SlotState::PendingPlace {
                        cloid: cloid.clone(),
                        px,
                        qty: target_qty,
                        ts_us: now,
                    },
                );
                let adp = Arc::clone(adp);
                let oms = Arc::clone(&self.oms);
                let tel = Arc::clone(&self.telemetry);
                let vbo = Arc::clone(&self.venue_backoff);
                let tst = Arc::clone(&self.toxic_state);
                let sym = symbol.to_string();
                tokio::spawn(async move {
                    tel.counters.maker_places.fetch_add(1, Ordering::Relaxed);
                    let out = adp
                        .place_maker_alo(MakerOrderReq {
                            symbol: sym.clone(),
                            side,
                            price: px,
                            qty: target_qty,
                            reduce_only,
                            client_order_id: cloid.clone(),
                        })
                        .await;
                    let ts = now_us();
                    match out.status {
                        OrderStatus::Open => {
                            {
                                let mut map = vbo.lock();
                                if map.get(&venue).map(|&(until, _)| ts >= until).unwrap_or(false) {
                                    map.remove(&venue);
                                }
                            }
                            let oid = out.order_id.unwrap_or_else(|| out.client_order_id.clone());
                            // Safety guard: if a hard-pull activated while place was in-flight, cancel immediately!
                            let pulled_now = tst
                                .lock()
                                .get(&sym)
                                .map(|st| match side {
                                    Side::Buy => ts < st.pull_bid_until_us,
                                    Side::Sell => ts < st.pull_ask_until_us,
                                })
                                .unwrap_or(false);
                            if pulled_now {
                                oms.lock().finish_place(&key, &cloid, SlotState::Flat);
                                let _ = adp.cancel_order(&sym, &oid, &out.client_order_id).await;
                                return;
                            }
                            debug!(
                                "[MAKER] {} {} {} OPEN @ {:.6} qty={:.6} rtt={:.1}ms",
                                venue, sym, side, px, target_qty, out.rtt_us as f64 / 1000.0
                            );
                            let adopted = oms.lock().finish_place(
                                &key,
                                &cloid,
                                SlotState::Resting {
                                    order_id: oid.clone(),
                                    cloid: out.client_order_id.clone(),
                                    px,
                                    qty: target_qty,
                                    remaining: target_qty,
                                    placed_ts_us: ts,
                                    last_modify_us: ts,
                                },
                            );
                            if !adopted {
                                // Slot was cleared/replaced while place was in-flight (e.g. emergency cancel) -> immediately cancel!
                                warn!(
                                    "[MAKER] {} {} {} placed {} after slot cleared — canceling immediately",
                                    venue, sym, side, oid
                                );
                                let _ = adp.cancel_order(&sym, &oid, &out.client_order_id).await;
                            }
                        }
                        OrderStatus::WouldCross => {
                            tel.counters.maker_would_cross.fetch_add(1, Ordering::Relaxed);
                            oms.lock().finish_place(&key, &cloid, SlotState::Flat);
                        }
                        _ => {
                            if out.rate_limited {
                                let mut map = vbo.lock();
                                let entry = map.entry(venue).or_insert((0, 0));
                                if ts >= entry.0 {
                                    entry.1 = (entry.1 + 1).min(4);
                                    let delay_sec = 3u64 * (1u64 << (entry.1 - 1));
                                    entry.0 = ts + (delay_sec as i64) * 1_000_000;
                                    warn!(
                                        "[BACKOFF] {} rate-limited/congested ({:?}) — pausing maker quotes for {}s",
                                        venue, out.err, delay_sec
                                    );
                                }
                            } else if let Some(err) = out.err {
                                warn!("[MAKER] {} {} {} place rejected: {}", venue, sym, side, err);
                            }
                            oms.lock().finish_place(&key, &cloid, SlotState::Flat);
                        }
                    }
                });
            }

            // 3. Currently Resting, no longer want a quote -> Cancel immediately
            (
                SlotState::Resting {
                    order_id,
                    cloid,
                    px: cur_px,
                    qty: cur_qty,
                    remaining,
                    placed_ts_us,
                    last_modify_us,
                },
                None,
            ) => {
                self.oms.lock().set(
                    key.clone(),
                    SlotState::PendingCancel {
                        order_id: order_id.clone(),
                        cloid: cloid.clone(),
                        ts_us: now,
                    },
                );
                let adp = Arc::clone(adp);
                let oms = Arc::clone(&self.oms);
                let tel = Arc::clone(&self.telemetry);
                let sym = symbol.to_string();
                tokio::spawn(async move {
                    tel.counters.maker_cancels.fetch_add(1, Ordering::Relaxed);
                    match adp.cancel_order(&sym, &order_id, &cloid).await {
                        Ok(()) => {
                            // CAS: only clear to Flat if slot is STILL PendingCancel(order_id)!
                            // Never wipe a newer order placed after private WS already delivered CANCELED.
                            oms.lock().finish_cancel(&key, &order_id, SlotState::Flat);
                        }
                        Err(e) => {
                            warn!(
                                "[MAKER] cancel {} {} {} ({}) failed (keeping tracked): {}",
                                venue, sym, side, order_id, e
                            );
                            oms.lock().finish_cancel(
                                &key,
                                &order_id,
                                SlotState::Resting {
                                    order_id: order_id.clone(),
                                    cloid,
                                    px: cur_px,
                                    qty: cur_qty,
                                    remaining,
                                    placed_ts_us,
                                    last_modify_us,
                                },
                            );
                        }
                    }
                });
            }

            // 4. Currently Resting, want quote at `px` -> Decide whether to 1-RTT Modify or Emergency Cancel!
            (
                SlotState::Resting {
                    order_id,
                    cloid,
                    px: cur_px,
                    qty: cur_qty,
                    remaining,
                    placed_ts_us,
                    last_modify_us,
                },
                Some(new_px),
            ) => {
                let diff_bps = ((new_px / cur_px) - 1.0).abs() * 1e4;
                let age_sec = (now - placed_ts_us) / 1_000_000;
                let since_mod_ms = (now - last_modify_us) / 1000;
                let consumed = remaining < 0.5 * cur_qty;

                // Positive `stale_adverse_bps` means resting quote is TOO AGGRESSIVE (underwater vs safe target!).
                let stale_adverse_bps = match side {
                    Side::Buy => (cur_px / new_px - 1.0) * 1e4,
                    Side::Sell => (new_px / cur_px - 1.0) * 1e4,
                };
                let moving_safer = stale_adverse_bps > 0.0;
                // Urgent defensive trigger: bypass debounce whenever resting quote drifts >= 4.0bp underwater
                // OR when toxic jump moves target >= 2.0bp safer!
                let urgent_adverse = stale_adverse_bps >= 4.0
                    || (is_toxic_urgent && moving_safer && diff_bps >= 2.0);
                // Conserve modify budget on non-adverse (extra-safe) drifts: require 1.5x requote_bps when moving more aggressive
                let eff_requote_bps = if moving_safer {
                    self.cfg.maker.requote_bps
                } else {
                    self.cfg.maker.requote_bps * 1.5
                };
                let regular_trigger = (diff_bps >= eff_requote_bps
                    || consumed
                    || age_sec >= self.cfg.maker.max_quote_age_sec as i64)
                    && since_mod_ms >= self.cfg.maker.modify_debounce_ms as i64;

                if !urgent_adverse && !regular_trigger {
                    return;
                }
                let in_backoff = self
                    .venue_backoff
                    .lock()
                    .get(&venue)
                    .map(|&(until_us, _)| now < until_us)
                    .unwrap_or(false);
                let slot_ok = !in_backoff && adp.try_acquire_maker_slot(true);
                if !slot_ok {
                    // CRITICAL SAFETY VALVE: if the resting quote is >= 4.0bp underwater and modify pacer/backoff
                    // cannot move it immediately, CANCEL it immediately rather than leaving a stale quote exposed!
                    if stale_adverse_bps >= 4.0 {
                        self.oms.lock().set(
                            key.clone(),
                            SlotState::PendingCancel {
                                order_id: order_id.clone(),
                                cloid: cloid.clone(),
                                ts_us: now,
                            },
                        );
                        let adp = Arc::clone(adp);
                        let oms = Arc::clone(&self.oms);
                        let tel = Arc::clone(&self.telemetry);
                        let sym = symbol.to_string();
                        tokio::spawn(async move {
                            tel.counters.maker_cancels.fetch_add(1, Ordering::Relaxed);
                            match adp.cancel_order(&sym, &order_id, &cloid).await {
                                Ok(()) => {
                                    oms.lock().finish_cancel(&key, &order_id, SlotState::Flat);
                                }
                                Err(_) => {
                                    oms.lock().finish_cancel(
                                        &key,
                                        &order_id,
                                        SlotState::Resting {
                                            order_id: order_id.clone(),
                                            cloid,
                                            px: cur_px,
                                            qty: cur_qty,
                                            remaining,
                                            placed_ts_us,
                                            last_modify_us,
                                        },
                                    );
                                }
                            }
                        });
                    }
                    return;
                }

                let new_cloid = self.next_cloid(venue);
                self.oms.lock().set(
                    key.clone(),
                    SlotState::PendingModify {
                        order_id: order_id.clone(),
                        old_cloid: cloid.clone(),
                        new_cloid: new_cloid.clone(),
                        target_px: new_px,
                        target_qty,
                        ts_us: now,
                    },
                );
                let adp = Arc::clone(adp);
                let oms = Arc::clone(&self.oms);
                let tel = Arc::clone(&self.telemetry);
                let vbo = Arc::clone(&self.venue_backoff);
                let tst = Arc::clone(&self.toxic_state);
                let sym = symbol.to_string();
                tokio::spawn(async move {
                    tel.counters.maker_modifies.fetch_add(1, Ordering::Relaxed);
                    let out = adp
                        .modify_maker(ModifyOrderReq {
                            symbol: sym.clone(),
                            order_id: order_id.clone(),
                            old_client_order_id: cloid.clone(),
                            new_client_order_id: new_cloid.clone(),
                            side,
                            new_price: new_px,
                            new_qty: target_qty,
                            reduce_only,
                        })
                        .await;
                    let ts = now_us();
                    if out.rate_limited {
                        let mut map = vbo.lock();
                        let entry = map.entry(venue).or_insert((0, 0));
                        if ts >= entry.0 {
                            entry.1 = (entry.1 + 1).min(4);
                            let delay_sec = 3u64 * (1u64 << (entry.1 - 1));
                            entry.0 = ts + (delay_sec as i64) * 1_000_000;
                            warn!(
                                "[BACKOFF] {} modify rate-limited/congested ({:?}) — pausing maker updates for {}s",
                                venue, out.err, delay_sec
                            );
                        }
                    } else if out.status == OrderStatus::Open {
                        let mut map = vbo.lock();
                        if map.get(&venue).map(|&(until, _)| ts >= until).unwrap_or(false) {
                            map.remove(&venue);
                        }
                    }
                    match out.status {
                        OrderStatus::Open => {
                            let oid = out.order_id.unwrap_or_else(|| order_id.clone());
                            // Safety guard: if hard-pull fired while modify was in-flight, cancel immediately!
                            let pulled_now = tst
                                .lock()
                                .get(&sym)
                                .map(|st| match side {
                                    Side::Buy => ts < st.pull_bid_until_us,
                                    Side::Sell => ts < st.pull_ask_until_us,
                                })
                                .unwrap_or(false);
                            if pulled_now {
                                oms.lock().finish_modify(&key, &order_id, &new_cloid, SlotState::Flat);
                                let _ = adp.cancel_order(&sym, &oid, &out.client_order_id).await;
                                return;
                            }
                            oms.lock().finish_modify(
                                &key,
                                &order_id,
                                &new_cloid,
                                SlotState::Resting {
                                    order_id: oid,
                                    cloid: out.client_order_id,
                                    px: new_px,
                                    qty: target_qty,
                                    remaining: target_qty,
                                    placed_ts_us: ts,
                                    last_modify_us: ts,
                                },
                            );
                        }
                        OrderStatus::Unknown => {
                            // Old order may STILL be live on the exchange (e.g. modify rejected or cancel 429).
                            oms.lock().finish_modify(
                                &key,
                                &order_id,
                                &new_cloid,
                                SlotState::Resting {
                                    order_id: order_id.clone(),
                                    cloid,
                                    px: cur_px,
                                    qty: cur_qty,
                                    remaining,
                                    placed_ts_us,
                                    last_modify_us: ts,
                                },
                            );
                        }
                        OrderStatus::WouldCross => {
                            tel.counters.maker_would_cross.fetch_add(1, Ordering::Relaxed);
                            oms.lock().finish_modify(&key, &order_id, &new_cloid, SlotState::Flat);
                        }
                        _ => {
                            oms.lock().finish_modify(&key, &order_id, &new_cloid, SlotState::Flat);
                        }
                    }
                });
            }

            _ => {}
        }
    }

    async fn emergency_cancel_all_makers(&self, reason: &str) {
        warn!("[SAFETY] emergency_cancel_all_makers triggered ({})", reason);
        if let Some(carry) = &self.carry {
            carry.cancel_active_maker().await;
        }
        let mut futs = Vec::new();
        for (&vid, adp) in &self.adapters {
            if adp.supports_maker() && self.is_mode_b_maker_venue(vid) {
                let a = Arc::clone(adp);
                futs.push(async move {
                    let r = a.cancel_all(None).await;
                    (vid, r)
                });
            }
        }
        let results = futures_util::future::join_all(futs).await;
        for (vid, r) in results {
            if let Err(e) = r {
                error!("[SAFETY] cancel_all on {} failed: {}", vid, e);
            }
            self.oms.lock().clear_venue(vid);
        }
    }

    async fn cancel_symbol_quotes(&self, sc: &SymbolConfig) {
        for &mv in &sc.maker_venues {
            if let Some(adp) = self.adapters.get(&mv) {
                let _ = adp.cancel_all(Some(&sc.symbol)).await;
            }
        }
        self.oms.lock().clear_symbol(&sc.symbol);
    }

    async fn housekeep_fast(self: &Arc<Self>, tracked: &[String]) {
        // Pre-snapshot hedge mid prices BEFORE acquiring telemetry or risk locks (prevents AB-BA deadlock!)
        let mids = self.snapshot_hedge_mids(tracked);

        // 1. Step 1s / 5s / 30s Markout tracker (updates per-side EWMA markouts on 1s markout!)
        self.telemetry.step_markouts(
            |sym| mids.get(sym).copied(),
            self.cfg.maker.markout_idle_halflife_sec,
        );

        // 2. Reclaim any stuck OMS slot (> 5s in Pending state)
        let expired = self.oms.lock().expire_stuck(5000);
        if expired > 0 {
            warn!("[OMS] reclaimed {} stuck in-flight order slot(s)", expired);
        }

        // 3. Check Level-4 global stop-loss / exposure breaker (ZERO nested books.read() inside risk.lock()!)
        let (halt_msg, risk_snap) = {
            let mut rm = self.risk.lock();
            let msg = rm.check_global_breakers(tracked, |s| mids.get(s).copied());
            let snap = rm.build_health_snapshot(tracked, |s| mids.get(s).copied());
            (msg, snap)
        };
        self.telemetry.update_risk_snapshot(risk_snap);
        if let Some(reason) = halt_msg {
            if self.telemetry.record_halt(reason.clone()) {
                error!("{}", reason);
                if !self.shadow_mode {
                    self.emergency_cancel_all_makers("level4_halt").await;
                }
                self.telemetry.notify_telegram_key("arb.risk_breaker", reason);
            }
        }

        // 4. Update Prometheus gauges for Lighter-RH RPM remaining
        if let Some(lrh) = self.adapters.get(&VenueId::LighterRh) {
            self.telemetry
                .set_gauge("arb_lighter_rpm_remaining", lrh.rate_limit_remaining() as f64);
        }
        self.telemetry
            .set_gauge("arb_active_quotes", self.oms.lock().active_quotes_count() as f64);

        // 5. Flush aged dust deltas if net exposure grew above min_notional
        if !self.shadow_mode {
            let now = now_us();
            let flush_us = (self.cfg.maker.dust_flush_ms as i64) * 1000;
            let to_flush: Vec<(SymbolConfig, f64)> = {
                let dmap = self.dust.lock();
                tracked
                    .iter()
                    .filter_map(|sym| {
                        let d = dmap.get(sym)?;
                        if d.signed_qty.abs() > 1e-12
                            && d.first_ts_us > 0
                            && now - d.first_ts_us >= flush_us
                            && now >= d.retry_after_us
                        {
                            let sc = self.sym_map.get(sym)?.clone();
                            Some((sc, d.signed_qty))
                        } else {
                            None
                        }
                    })
                    .collect()
            };
            for (sc, delta) in to_flush {
                if let Some(mid) = self.lookup_hedge_mid(&sc.symbol) {
                    if delta.abs() * mid >= 10.5 {
                        let fake_fill = FillEvent {
                            venue: sc.maker_venues[0],
                            symbol: sc.symbol.clone(),
                            order_id: "dust-flush".into(),
                            client_order_id: "dust-flush".into(),
                            trade_id: format!("dust-{now}"),
                            side: if delta < 0.0 { Side::Buy } else { Side::Sell },
                            qty_delta: 0.0, // dust already holds the qty
                            price: mid,
                            fee_usd: 0.0,
                            is_maker: true,
                            exchange_ts_us: now,
                            recv_ts_us: now,
                        };
                        let eng = Arc::clone(self);
                        tokio::spawn(async move {
                            eng.hedge_maker_fill(sc, fake_fill).await;
                        });
                    }
                }
            }
        }
    }

    async fn reconcile_once(&self, tracked: &[String]) {
        let mut futs = Vec::new();
        for (&vid, adp) in &self.adapters {
            if vid == VenueId::BinanceF {
                continue; // read-only leader signal feed has no trading account
            }
            if vid == VenueId::HlMain && !self.cfg.carry.enabled {
                continue; // read-only leader when Mode A Carry is disabled
            }
            let a = Arc::clone(adp);
            futs.push(async move { (vid, a.fetch_account_snapshot().await) });
        }
        let mut snaps = Vec::new();
        for (vid, res) in futures_util::future::join_all(futs).await {
            match res {
                Ok(snap) => snaps.push(snap),
                Err(e) => {
                    if self.shadow_mode {
                        debug!("[reconcile] {} snapshot err: {}", vid, e);
                    } else {
                        warn!("[reconcile] {} snapshot err: {}", vid, e);
                    }
                }
            }
        }
        // Load co-located perp-vol-rs cumulative per-venue realized cashflow ledger (local atomic JSON, <0.05ms)
        let ext_vol_cashflows = self.load_external_vol_ledger();
        let day = chrono::Utc::now().with_timezone(&chrono_tz::Asia::Shanghai)
            .format("%Y-%m-%d").to_string();
        let basis = crate::daily::DayBasis::read(&self.cfg.telemetry.log_dir, &day);
        if basis.is_none() {
            warn!("[DAILY-BASIS] missing reference for {}, retaining same-day balances", day);
        }
        let mut venue_map = HashMap::new();
        let mut synced_venues = Vec::new();
        let mut deferred_venues = Vec::new();

        let finalize_reconcile = |rm: &mut RiskManager,
                                  venue_map: &mut HashMap<String, f64>,
                                  day: String,
                                  basis: Option<crate::daily::DayBasis>| {
            rm.refresh_day(day, basis);
            // Partial responses must not remove a previously synchronized
            // venue from the per-venue equity series while it remains in total.
            for (venue, acct) in &rm.accounts {
                venue_map
                    .entry(venue.as_str().to_string())
                    .or_insert(acct.isolated_equity_usd);
            }
            let mut lp = HashMap::new();
            for sym in tracked {
                for &v in &[
                    VenueId::Arcus,
                    VenueId::EntropyIo,
                    VenueId::HlMain,
                    VenueId::HlXyz,
                    VenueId::LighterRh,
                    VenueId::LighterMain,
                    VenueId::PopDex,
                    VenueId::Bulk,
                    VenueId::Backpack,
                    VenueId::Ondo,
                ] {
                    let q = rm.position(v, sym);
                    if q.abs() > 1e-9 {
                        lp.insert((v, sym.clone()), q);
                    }
                }
            }
            (
                rm.total_equity_usd(),
                rm.total_pnl_delta_usd(),
                rm.total_raw_equity_usd(),
                rm.total_external_offset_usd(),
                lp,
            )
        };

        let mut day_basis = Some((day, basis));

        let first_pass = {
            let mut rm = self.risk.lock();
            if let Some(ext_map) = ext_vol_cashflows {
                rm.set_external_realized_cashflows(ext_map);
            }
            for snap in &snaps {
                let deferred = rm.adopt_snapshot(snap, self.cfg.general.reconcile_grace_sec, tracked);
                if let Some(v) = snap.venue {
                    if deferred {
                        deferred_venues.push(v);
                    } else {
                        venue_map.insert(v.as_str().to_string(), rm.isolated_venue_equity(v));
                        synced_venues.push(v);
                    }
                }
            }
            if deferred_venues.is_empty() {
                let (d, b) = day_basis.take().unwrap();
                Some(finalize_reconcile(&mut rm, &mut venue_map, d, b))
            } else {
                None
            }
        };

        let (tot, delta, raw_tot, vol_off, live_positions) = if let Some(res) = first_pass {
            res
        } else {
            warn!(
                "[reconcile] {:?} returned empty positions while holding open tracked inventory — re-fetching in 1s to confirm",
                deferred_venues
            );
            tokio::time::sleep(Duration::from_secs(1)).await;
            let mut confirm_futs = Vec::new();
            for &vid in &deferred_venues {
                if let Some(adp) = self.adapters.get(&vid).cloned() {
                    confirm_futs.push(async move { (vid, adp.fetch_account_snapshot().await) });
                }
            }
            let mut confirm_snaps = Vec::new();
            for (vid, res) in futures_util::future::join_all(confirm_futs).await {
                match res {
                    Ok(snap) => confirm_snaps.push((vid, snap)),
                    Err(e) => warn!(
                        "[reconcile] {} confirm re-fetch err: {} — preserving prior positions",
                        vid, e
                    ),
                }
            }
            let mut rm = self.risk.lock();
            for (vid, snap) in &confirm_snaps {
                let still_deferred = rm.adopt_snapshot(snap, self.cfg.general.reconcile_grace_sec, tracked);
                if !still_deferred {
                    if snap.positions.is_empty() {
                        warn!("[reconcile] {} confirmed empty positions on 2nd fetch — applied wipe", vid);
                    } else {
                        info!(
                            "[reconcile] {} recovered {} position(s) on confirm re-fetch — false empty wipe prevented",
                            vid,
                            snap.positions.len()
                        );
                    }
                    venue_map.insert(vid.as_str().to_string(), rm.isolated_venue_equity(*vid));
                    synced_venues.push(*vid);
                }
            }
            let (d, b) = day_basis.take().unwrap();
            finalize_reconcile(&mut rm, &mut venue_map, d, b)
        };
        if !synced_venues.is_empty() {
            self.entry_basis
                .lock()
                .sync_with_live_positions(&synced_venues, &live_positions);
        }
        if !venue_map.is_empty() {
            self.telemetry.record_equity(EquityLogRecord {
                ts_us: now_us(),
                total_equity_usd: tot,
                delta_from_start_usd: delta,
                venues: venue_map,
                raw_total_equity_usd: Some(raw_tot),
                vol_offset_usd: Some(vol_off),
            });
        }
        // Audit live open orders ONLY on active Mode B maker venues every reconcile cycle
        // (preserving any in-flight Mode A Carry Maker order IDs so they are never falsely pruned!).
        if !self.shadow_mode {
            for (&vid, adp) in &self.adapters {
                if adp.supports_maker() && self.is_mode_b_maker_venue(vid) {
                    let mut tracked_ids = self.oms.lock().tracked_order_ids(vid);
                    if let Some(carry) = &self.carry {
                        for oid in carry.active_maker_order_ids(vid) {
                            tracked_ids.insert(oid);
                        }
                    }
                    let pruned = adp.audit_orphan_orders(&tracked_ids).await;
                    if pruned > 0 {
                        warn!("[AUDIT] pruned {} orphan order(s) on {}", pruned, vid);
                    }
                }
            }
        }
    }

    fn log_status(&self, tracked: &[String]) {
        let (p50, p95, nlat) = self.telemetry.latency_percentiles_ms();
        let c = &self.telemetry.counters;
        let lrh_rem = self
            .adapters
            .get(&VenueId::LighterRh)
            .map(|a| a.rate_limit_remaining())
            .unwrap_or(0);
        let usdg_bps = self.usdg_tracker.lock().implied_usdc_over_usdg_bps;
        let (tot_eq, pnl_d, pos_summary) = {
            let rm = self.risk.lock();
            let mut ps = Vec::new();
            for sym in tracked {
                let net = rm.net_delta(sym);
                let arc = rm.position(VenueId::Arcus, sym);
                let ent = rm.position(VenueId::EntropyIo, sym);
                let hlm = rm.position(VenueId::HlMain, sym);
                let xyz = rm.position(VenueId::HlXyz, sym);
                let lrh = rm.position(VenueId::LighterRh, sym);
                let lmn = rm.position(VenueId::LighterMain, sym);
                let pdx = rm.position(VenueId::PopDex, sym);
                let blk = rm.position(VenueId::Bulk, sym);
                let bpk = rm.position(VenueId::Backpack, sym);
                let ond = rm.position(VenueId::Ondo, sym);
                if arc.abs()
                    + ent.abs()
                    + hlm.abs()
                    + xyz.abs()
                    + lrh.abs()
                    + lmn.abs()
                    + pdx.abs()
                    + blk.abs()
                    + bpk.abs()
                    + ond.abs()
                    > 1e-9
                {
                    let mut p = String::new();
                    if hlm.abs() > 1e-9 {
                        p.push_str(&format!("H:{hlm:+.4} "));
                    }
                    if xyz.abs() > 1e-9 {
                        p.push_str(&format!("X:{xyz:+.4} "));
                    }
                    if lmn.abs() > 1e-9 {
                        p.push_str(&format!("LM:{lmn:+.4} "));
                    }
                    if pdx.abs() > 1e-9 {
                        p.push_str(&format!("PD:{pdx:+.4} "));
                    }
                    if blk.abs() > 1e-9 {
                        p.push_str(&format!("B:{blk:+.4} "));
                    }
                    if bpk.abs() > 1e-9 {
                        p.push_str(&format!("BP:{bpk:+.4} "));
                    }
                    if ond.abs() > 1e-9 {
                        p.push_str(&format!("ON:{ond:+.4} "));
                    }
                    ps.push(format!("{sym}({p}A:{arc:+.4} E:{ent:+.4} L:{lrh:+.4} net:{net:+.4})"));
                }
            }
            (rm.total_equity_usd(), rm.total_pnl_delta_usd(), ps.join(" "))
        };
        let carry_str = match &self.carry {
            Some(ce) => {
                let s = ce.summary();
                format!(
                    " | carry={}({:.0}/leg {:+.1}% ${:+.2}/d)",
                    s.active_count, s.notional_usd, s.weighted_apr_pct, s.est_daily_usd
                )
            }
            None => String::new(),
        };
        info!(
            "[STATUS] eq=${:.2} ({:+.4}) | usdg_fx={:+.2}bp | lrh_rpm_rem={} | q_act={} places={} mods={} fills={} hdg={}/{} f2h={:.1}/{:.1}ms(n={}) tox={}{} | pos=[{}]",
            tot_eq,
            pnl_d,
            usdg_bps,
            lrh_rem,
            self.oms.lock().active_quotes_count(),
            c.maker_places.load(Ordering::Relaxed),
            c.maker_modifies.load(Ordering::Relaxed),
            c.maker_fills.load(Ordering::Relaxed),
            c.hedge_ok.load(Ordering::Relaxed),
            c.hedge_sends.load(Ordering::Relaxed),
            p50,
            p95,
            nlat,
            c.toxic_defenses.load(Ordering::Relaxed),
            carry_str,
            pos_summary
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_entry_basis_store_vwap_reduce_flip_and_persist() {
        let tmp_path = format!("/tmp/arb_entry_basis_test_{}.json", now_us());
        let mut store = EntryBasisStore::load(tmp_path.clone());

        // 1. Open Long +1.0 at maker=99.90, hedge=100.00 => entry_basis = -10.0bp
        let eb1 = store
            .record_hedged_fill(VenueId::Arcus, "NVDA", 1.0, 99.90, 100.00)
            .unwrap();
        assert!((eb1 - (-10.0)).abs() < 1e-6);

        // 2. Add Long +1.0 at maker=99.94, hedge=100.00 => -6.0bp => VWAP = -8.0bp
        let eb2 = store
            .record_hedged_fill(VenueId::Arcus, "NVDA", 1.0, 99.94, 100.00)
            .unwrap();
        assert!((eb2 - (-8.0)).abs() < 1e-6);

        // 3. Partial reduce -0.5 at maker=100.00, hedge=100.00 => keeps avg_entry_basis = -8.0bp!
        let eb3 = store
            .record_hedged_fill(VenueId::Arcus, "NVDA", -0.5, 100.00, 100.00)
            .unwrap();
        assert!((eb3 - (-8.0)).abs() < 1e-6);
        assert_eq!(store.get_for_pos(VenueId::Arcus, "NVDA", 1.5), Some(eb3));
        // Opposite sign query must return None!
        assert_eq!(store.get_for_pos(VenueId::Arcus, "NVDA", -1.5), None);

        // 4. Reload from disk preserves persisted lot
        let mut reloaded = EntryBasisStore::load(tmp_path.clone());
        assert!((reloaded.get_for_pos(VenueId::Arcus, "NVDA", 1.5).unwrap() - (-8.0)).abs() < 1e-6);

        // 5. Flip across zero (-2.0) at +4.0bp => remaining -0.5 Short lot has entry_basis = +4.0bp!
        let eb4 = reloaded
            .record_hedged_fill(VenueId::Arcus, "NVDA", -2.0, 100.04, 100.00)
            .unwrap();
        assert!((eb4 - 4.0).abs() < 1e-6);
        assert!(reloaded.get_for_pos(VenueId::Arcus, "NVDA", -0.5).is_some());

        // 6. Full close (+0.5) removes lot cleanly
        let eb5 = reloaded.record_hedged_fill(VenueId::Arcus, "NVDA", 0.5, 99.98, 100.00);
        assert!(eb5.is_none());
        assert!(reloaded.get_for_pos(VenueId::Arcus, "NVDA", -0.5).is_none());

        let _ = std::fs::remove_file(&tmp_path);
    }

    #[test]
    fn test_disjoint_books_risk_specs_locking_never_deadlocks_under_ws_writers() {
        use arb_core::{OrderBook, RiskConfig};
        use parking_lot::RwLock;
        use std::sync::atomic::AtomicUsize;

        let books: SharedBooks = Arc::new(RwLock::new(HashMap::new()));
        let specs: SharedSpecs = Arc::new(RwLock::new(HashMap::new()));
        let risk_cfg: RiskConfig = toml::from_str("").unwrap();
        let risk = Arc::new(Mutex::new(RiskManager::new(risk_cfg, Vec::new())));
        let done = Arc::new(AtomicUsize::new(0));

        // Seed one book + spec
        {
            let mut ob = OrderBook::default();
            ob.apply_snapshot(vec![(100.0, 50.0)], vec![(100.1, 50.0)], 1);
            books.write().insert((VenueId::LighterMain, "BTC".into()), ob);
        }

        let iters = 5_000usize;
        let b1 = Arc::clone(&books);
        let d1 = Arc::clone(&done);
        // Thread 1: high-frequency WS book writer (triggers parking_lot write-preferring lock_shared_slow!)
        let t_ws = std::thread::spawn(move || {
            for i in 0..iters {
                let mut g = b1.write();
                if let Some(ob) = g.get_mut(&(VenueId::LighterMain, "BTC".into())) {
                    ob.apply_snapshot(vec![(100.0, 50.0 + (i % 5) as f64)], vec![(100.1, 50.0)], i as u64);
                }
            }
            d1.fetch_add(1, Ordering::Release);
        });

        // Thread 2: Carry score_specific_pair pattern (strictly disjoint specs -> books -> risk)
        let b2 = Arc::clone(&books);
        let s2 = Arc::clone(&specs);
        let r2 = Arc::clone(&risk);
        let d2 = Arc::clone(&done);
        let t_carry = std::thread::spawn(move || {
            for _ in 0..iters {
                let _has_spec = { s2.read().contains_key(&(VenueId::LighterMain, "BTC".into())) };
                let _mid = {
                    b2.read()
                        .get(&(VenueId::LighterMain, "BTC".into()))
                        .and_then(|b| b.bbo())
                        .map(|b| b.mid)
                };
                let _free = { r2.lock().effective_free_margin_ratio(VenueId::LighterMain) };
            }
            d2.fetch_add(1, Ordering::Release);
        });

        // Thread 3: Engine housekeep_fast pattern (snapshot mids first, THEN check_global_breakers under risk.lock())
        let b3 = Arc::clone(&books);
        let r3 = Arc::clone(&risk);
        let d3 = Arc::clone(&done);
        let t_eng = std::thread::spawn(move || {
            let tracked = vec!["BTC".to_string()];
            for _ in 0..iters {
                let mids: HashMap<String, f64> = {
                    let g = b3.read();
                    let mut m = HashMap::new();
                    if let Some(b) = g.get(&(VenueId::LighterMain, "BTC".into())).and_then(|b| b.bbo()) {
                        m.insert("BTC".to_string(), b.mid);
                    }
                    m
                };
                let _ = r3.lock().check_global_breakers(&tracked, |s| mids.get(s).copied());
            }
            d3.fetch_add(1, Ordering::Release);
        });

        t_ws.join().expect("ws writer thread panicked");
        t_carry.join().expect("carry thread panicked");
        t_eng.join().expect("engine thread panicked");
        assert_eq!(done.load(Ordering::Acquire), 3);
    }
}
