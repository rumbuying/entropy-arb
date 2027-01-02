use crate::guard::{evaluate_rolling_wear, GlobalRiskConfig, SharedAccountGuard};
use crate::mm_exec::MmSymbolRuntime;
use anyhow::{anyhow, Result};
use chrono::{Timelike, Utc};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch, Notify};
use tokio::time::MissedTickBehavior;
use tracing::{error, info, warn};
use vol_core::{
    best_executable_edge, choose_direction_with_basis, compute_chase_maker_price,
    compute_entry_quote, compute_exit_quote, compute_ioc_price, is_tradfi_metal_symbol,
    is_tradfi_metal_weekend_closed, now_ms, pacer_allows_new_cycle, quantize_common_qty,
    score_symbol, AccountSnapshot, AssetClass, AttributionSummary, CyclePhase, CycleRecord,
    DirectionPolicy, DualEwmaBasis, FillEvent, ForeignOccupancy, JitterRng, MarketBbo,
    MarkoutTracker, OrderPolicy, Side, StaleQuoteTracker, SymbolScore, TaskStatus, ToxicGuard,
    UsEquitySession, UsdgFxTracker, VenueId, VolMode, VolTaskConfig,
};
use vol_store::{StoredTask, VolStore, WearSnapshot};
use vol_venues::{
    BinanceFuturesLeader, PacerStats, PlaceLimitReq, SharedBbos, SharedSpecs, VenueEvent, VolVenue,
};

/// Build a compact ASCII client order ID (`<= 29 bytes`, hyphens only — no `'_'` because
/// PopDEX Order precompile rejects underscores) that clearly identifies `vol-bot` ownership (`vol-` prefix).
pub(crate) fn make_vol_cloid(task_id: &str, ts_ms: i64, suffix: &str) -> String {
    let tag: String = task_id
        .chars()
        .map(|c| if c == '_' { '-' } else { c })
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(12)
        .collect();
    format!("vol-{}-{:08x}-{}", tag, (ts_ms as u64) & 0xFFFF_FFFF, suffix)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackedOrder {
    pub venue: VenueId,
    pub symbol: String,
    pub order_id: String,
    pub client_order_id: String,
    pub side: Side,
    pub price: f64,
    pub qty: f64,
    pub reduce_only: bool,
    pub is_hedge: bool,
    pub is_exit: bool,
    pub is_chase_maker: bool,
    pub placed_ts_ms: i64,
    #[serde(default)]
    pub recorded_filled_qty: f64,
}

#[derive(Debug, Clone)]
pub(crate) struct OrderOwnership {
    pub task_id: String,
    pub cycle_id: String,
    pub symbol: String,
    pub side: Side,
    pub is_hedge: bool,
    pub is_exit: bool,
}

#[derive(Default)]
struct CoalescedMarket {
    leader_ticks: HashMap<String, (f64, f64, f64, i64)>,
    bbos: HashMap<(VenueId, String), MarketBbo>,
}

const ENTRY_CANCEL_CONFIRM_GRACE_MS: i64 = 400;
const ENTRY_CANCEL_POLL_MS: i64 = 2_500;
const HEDGE_IOC_INFLIGHT_GRACE_MS: i64 = 2_500;
const CHASE_CANCEL_GRACE_MS: i64 = 450;
const ESCAPE_INFLIGHT_GRACE_MS: i64 = 3_000;
const ESCAPE_RECONCILE_EVERY: u32 = 2;
const MAX_CONSECUTIVE_HEDGE_ERRORS: u32 = 5;
/// Hard ceiling on time spent in QuotingExit before escalating to Escaping (prevents multi-hour deadlocks).
const MAX_QUOTING_EXIT_SECS: u64 = 1_800;
/// US equity PreClose (15:48-15:58 ET): escalate to Escaping after 5 minutes so positions always close before 16:00 ET.
const US_EQUITY_PRECLOSE_FORCE_ESCAPE_SECS: u64 = 300;
/// US equity Extended/Closed fallback: if live books are tight, allow 3 minutes of PostOnly BBO before escalating to Escaping.
const US_EQUITY_AFTERHOURS_FORCE_ESCAPE_SECS: u64 = 180;
const US_EQUITY_AFTERHOURS_MAX_PRIMARY_SPREAD_BPS: f64 = 6.0;
const US_EQUITY_AFTERHOURS_MAX_HEDGE_SPREAD_BPS: f64 = 10.0;

#[derive(Debug, Clone)]
pub struct ActiveCycleState {
    pub cycle: CycleRecord,
    pub active_order: Option<TrackedOrder>,
    pub chase_started_ts_ms: Option<i64>,
    pub chase_start_leader_mid: Option<f64>,
    pub entry_leader_mid: Option<f64>,
    pub exit_started_ts_ms: Option<i64>,
    pub last_funding_ts_ms: i64,
    pub last_requote_ts_ms: i64,
    pub flatten_requested: bool,
    pub entry_cancel_requested_ms: Option<i64>,
    pub entry_cancel_reason: Option<String>,
    pub entry_order_closed_ms: Option<i64>,
    pub entry_cancel_retries: u32,
    pub consecutive_hedge_errors: u32,
    pub next_hedge_retry_ms: i64,
    pub consecutive_escape_errors: u32,
    pub next_escape_retry_ms: i64,
    pub escape_attempts: u32,
}

impl ActiveCycleState {
    fn new(cycle: CycleRecord, active_order: Option<TrackedOrder>, now: i64) -> Self {
        Self {
            cycle,
            active_order,
            chase_started_ts_ms: None,
            chase_start_leader_mid: None,
            entry_leader_mid: None,
            exit_started_ts_ms: None,
            last_funding_ts_ms: now,
            last_requote_ts_ms: now,
            flatten_requested: false,
            entry_cancel_requested_ms: None,
            entry_cancel_reason: None,
            entry_order_closed_ms: None,
            entry_cancel_retries: 0,
            consecutive_hedge_errors: 0,
            next_hedge_retry_ms: 0,
            consecutive_escape_errors: 0,
            next_escape_retry_ms: 0,
            escape_attempts: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct TaskRuntime {
    pub stored: StoredTask,
    pub active_cycle: Option<ActiveCycleState>,
    pub mm_syms: HashMap<String, MmSymbolRuntime>,
    pub stop_flatten: bool,
    pub last_direction: Option<Side>,
    pub cooldown_until_ms: i64,
    pub wear_widen_bps: f64,
    pub rolling_wear_bps: f64,
    pub rolling_window_vol_usd: f64,
    pub today_target_vol_usd: f64,
    pub today_net_pnl_usd: f64,
    pub last_note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskView {
    pub config: VolTaskConfig,
    pub status: TaskStatus,
    pub status_reason: Option<String>,
    pub active_cycle: Option<CycleRecord>,
    pub active_order: Option<TrackedOrder>,
    pub rolling_wear_bps: f64,
    pub rolling_window_vol_usd: f64,
    pub today_target_vol_usd: f64,
    pub today_net_pnl_usd: f64,
    pub wear_widen_bps: f64,
    pub cooldown_remaining_secs: i64,
    pub last_note: Option<String>,
    #[serde(default)]
    pub pending_confirm_orders: Vec<TrackedOrder>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VenueHealthView {
    pub venue: VenueId,
    pub configured: bool,
    pub stream_healthy: bool,
    pub equity_usd: f64,
    pub free_margin_usd: f64,
    pub free_margin_ratio: f64,
    pub open_positions_count: usize,
    pub pacer: PacerStats,
    #[serde(default)]
    pub today_volume_usd: f64,
    #[serde(default)]
    pub all_time_volume_usd: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EngineStatusSnapshot {
    pub dry_run: bool,
    pub sim_mode: bool,
    pub binance_leader_healthy: bool,
    pub us_equity_session: UsEquitySession,
    pub usdg_fx_bps: f64,
    pub active_bulk_oi_usd: f64,
    pub active_arcus_oi_usd: f64,
    #[serde(default)]
    pub active_popdex_oi_usd: f64,
    pub today_summary: AttributionSummary,
    pub all_time_summary: AttributionSummary,
    pub global_daily_burn_cap_usd: f64,
    pub venues: Vec<VenueHealthView>,
    pub tasks: Vec<TaskView>,
    pub conflicts: Vec<ForeignOccupancy>,
    pub symbol_scores: Vec<SymbolScore>,
    pub updated_ts_ms: i64,
}

pub enum EngineCmd {
    CreateTask {
        config: VolTaskConfig,
        auto_start: bool,
        reply: oneshot::Sender<Result<TaskView>>,
    },
    StartTask {
        id: String,
        reply: oneshot::Sender<Result<TaskView>>,
    },
    PauseTask {
        id: String,
        reply: oneshot::Sender<Result<TaskView>>,
    },
    StopTask {
        id: String,
        flatten: bool,
        reason: String,
        reply: oneshot::Sender<Result<TaskView>>,
    },
    UpdateTask {
        id: String,
        config: VolTaskConfig,
        reply: oneshot::Sender<Result<TaskView>>,
    },
    DeleteTask {
        id: String,
        reply: oneshot::Sender<Result<()>>,
    },
    ForceReconcile {
        reply: oneshot::Sender<Result<()>>,
    },
    /// Operator manual reconciliation for an unconfirmable M5 order after verifying on the exchange.
    ResolvePendingOrder {
        task_id: String,
        venue: VenueId,
        order_id: String,
        filled_qty: f64,
        avg_px: f64,
        reply: oneshot::Sender<Result<TaskView>>,
    },
}

#[derive(Clone)]
pub struct EngineHandle {
    pub cmd_tx: mpsc::Sender<EngineCmd>,
    pub snapshot: Arc<RwLock<EngineStatusSnapshot>>,
    pub store: Arc<VolStore>,
}

pub struct VolEngine {
    pub(crate) venues: HashMap<VenueId, Arc<dyn VolVenue>>,
    binance_leader: Option<Arc<BinanceFuturesLeader>>,
    pub(crate) specs: SharedSpecs,
    pub(crate) bbos: SharedBbos,
    pub(crate) store: Arc<VolStore>,
    pub(crate) risk: GlobalRiskConfig,
    pub(crate) sim_mode: bool,
    pub(crate) guard: SharedAccountGuard,
    toxic: ToxicGuard,
    pub(crate) markout: MarkoutTracker,
    stale_quotes: StaleQuoteTracker,
    usdg_fx: UsdgFxTracker,
    basis_map: HashMap<(VenueId, VenueId, String), DualEwmaBasis>,
    pub(crate) accounts: HashMap<VenueId, AccountSnapshot>,
    pub(crate) tasks: HashMap<String, TaskRuntime>,
    /// Recently owned order IDs / cloids strictly bound to (task_id, cycle_id, symbol, side)
    pub(crate) owned_orders_by_id: HashMap<(VenueId, String), OrderOwnership>,
    pub(crate) owned_orders_by_cloid: HashMap<(VenueId, String), OrderOwnership>,
    /// 15s ring buffer of WS fills that arrived before HTTP place_limit ACK (e.g. fast Bulk/Lighter fills)
    unmatched_recent_fills: VecDeque<(i64, FillEvent)>,
    /// Deduplication set for unconfirmable-order alerts so we alert once per `(venue, order_id)`
    pub(crate) pending_confirm_alerted: HashSet<(VenueId, String)>,
    rng: JitterRng,
    snapshot: Arc<RwLock<EngineStatusSnapshot>>,
    reconcile_interval_secs: u64,
    last_wear_snap_ms: i64,
    cached_today_summary: AttributionSummary,
    cached_all_time_summary: AttributionSummary,
    cached_summaries_day_ms: i64,
    cmd_rx: mpsc::Receiver<EngineCmd>,
    event_rx: Option<mpsc::Receiver<VenueEvent>>,
    priority_tx: mpsc::UnboundedSender<VenueEvent>,
    priority_rx: mpsc::UnboundedReceiver<VenueEvent>,
    flush_tx: Option<mpsc::UnboundedSender<oneshot::Sender<()>>>,
    event_tx: mpsc::Sender<VenueEvent>,
    tg_client: Option<(reqwest::Client, String, String)>,
}

const DEFAULT_TG_PREFS_PATH: &str =
    "/root/code/entropy/entropy-ledger/data/telegram_prefs.json";

fn is_telegram_rule_enabled(rule_key: &str) -> bool {
    let path = std::env::var("ENTROPY_TG_PREFS_PATH")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_TG_PREFS_PATH.to_string());
    is_telegram_rule_enabled_at(std::path::Path::new(&path), rule_key)
}

fn is_telegram_rule_enabled_at(path: &std::path::Path, rule_key: &str) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return true;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return true;
    };
    if val.get("enabled").and_then(|v| v.as_bool()) == Some(false) {
        return false;
    }
    if let Some(rules) = val.get("rules").and_then(|v| v.as_object()) {
        if let Some(flag) = rules.get(rule_key).and_then(|v| v.as_bool()) {
            return flag;
        }
    }
    true
}

impl VolEngine {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        venues: HashMap<VenueId, Arc<dyn VolVenue>>,
        binance_leader: Option<Arc<BinanceFuturesLeader>>,
        specs: SharedSpecs,
        bbos: SharedBbos,
        store: Arc<VolStore>,
        risk: GlobalRiskConfig,
        sim_mode: bool,
        reconcile_interval_secs: u64,
        seed: Option<u64>,
    ) -> Result<(Self, EngineHandle)> {
        let (cmd_tx, cmd_rx) = mpsc::channel(128);
        let (event_tx, event_rx) = mpsc::channel(4096);
        let (priority_tx, priority_rx) = mpsc::unbounded_channel();
        let guard = SharedAccountGuard::new(&risk.static_exclusions);
        let snapshot = Arc::new(RwLock::new(EngineStatusSnapshot {
            dry_run: risk.dry_run,
            sim_mode,
            binance_leader_healthy: false,
            us_equity_session: UsEquitySession::now(),
            usdg_fx_bps: 0.0,
            active_bulk_oi_usd: 0.0,
            active_arcus_oi_usd: 0.0,
            active_popdex_oi_usd: 0.0,
            today_summary: AttributionSummary::default(),
            all_time_summary: AttributionSummary::default(),
            global_daily_burn_cap_usd: risk.max_global_daily_burn_usd,
            venues: Vec::new(),
            tasks: Vec::new(),
            conflicts: guard.list_conflicts(),
            symbol_scores: Vec::new(),
            updated_ts_ms: now_ms(),
        }));

        let tg_client = if sim_mode {
            None
        } else {
            let tok = std::env::var("VOL_TG_BOT_TOKEN")
                .or_else(|_| std::env::var("TG_BOT_TOKEN"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let chat = std::env::var("VOL_TG_CHAT_ID")
                .or_else(|_| std::env::var("TG_CHAT_ID"))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            match (tok, chat) {
                (Some(t), Some(c)) => {
                    info!("[vol-engine] Telegram halt notifier enabled");
                    Some((
                        reqwest::Client::builder()
                            .timeout(Duration::from_secs(8))
                            .build()
                            .unwrap_or_default(),
                        t,
                        c,
                    ))
                }
                _ => None,
            }
        };

        let mut engine = Self {
            venues,
            binance_leader,
            specs,
            bbos,
            store: store.clone(),
            risk,
            sim_mode,
            guard,
            toxic: ToxicGuard::new(250, 2500),
            markout: MarkoutTracker::default(),
            stale_quotes: StaleQuoteTracker::default(),
            usdg_fx: UsdgFxTracker::default(),
            basis_map: HashMap::new(),
            accounts: HashMap::new(),
            tasks: HashMap::new(),
            owned_orders_by_id: HashMap::new(),
            owned_orders_by_cloid: HashMap::new(),
            unmatched_recent_fills: VecDeque::new(),
            pending_confirm_alerted: HashSet::new(),
            rng: JitterRng::from_seed(seed.unwrap_or_else(|| now_ms() as u64 ^ 0x517C_C1B7_2722_0A95)),
            snapshot: snapshot.clone(),
            reconcile_interval_secs: reconcile_interval_secs.max(5),
            last_wear_snap_ms: 0,
            cached_today_summary: AttributionSummary::default(),
            cached_all_time_summary: AttributionSummary::default(),
            cached_summaries_day_ms: 0,
            cmd_rx,
            event_rx: Some(event_rx),
            priority_tx,
            priority_rx,
            flush_tx: None,
            event_tx,
            tg_client,
        };
        engine.restore_from_store()?;

        let handle = EngineHandle {
            cmd_tx,
            snapshot,
            store,
        };
        Ok((engine, handle))
    }

    pub fn event_sender(&self) -> mpsc::Sender<VenueEvent> {
        self.event_tx.clone()
    }

    pub(crate) fn check_m5_venue_support(&self, cfg: &VolTaskConfig) -> Result<()> {
        if cfg.mode != VolMode::SingleVenueMm || self.risk.dry_run || self.sim_mode {
            return Ok(());
        }
        let supported = self
            .venues
            .get(&cfg.primary_venue)
            .map(|v| v.supports_order_fill_lookup())
            .unwrap_or(false);
        if !supported {
            return Err(anyhow!(
                "Mode M5 live execution requires authoritative per-order fill/terminal lookup, which venue '{}' does not support (supported: PopDex, Arcus); refusing to run live M5 to prevent unrecoverable cancel/restart state",
                cfg.primary_venue
            ));
        }
        Ok(())
    }

    pub(crate) fn notify_telegram(&self, rule_key: &str, text: String) {
        if self.sim_mode {
            return;
        }
        if !is_telegram_rule_enabled(rule_key) {
            info!("[vol-engine] TG muted by prefs for key={rule_key}");
            return;
        }
        if let Some((client, tok, chat)) = &self.tg_client {
            let client = client.clone();
            let url = format!("https://api.telegram.org/bot{tok}/sendMessage");
            let chat = chat.clone();
            tokio::spawn(async move {
                let _ = client
                    .post(&url)
                    .json(&serde_json::json!({
                        "chat_id": chat,
                        "text": text,
                        "disable_web_page_preview": true
                    }))
                    .send()
                    .await;
            });
        }
    }

    fn restore_from_store(&mut self) -> Result<()> {
        let stored_tasks = self.store.load_tasks()?;
        for mut st in stored_tasks {
            if st.status == TaskStatus::Running {
                if let Err(err) = self.check_m5_venue_support(&st.config) {
                    let msg = err.to_string();
                    error!("[vol-engine] [{}] startup gate blocked live M5: {}", st.config.id, msg);
                    st.status = TaskStatus::Paused;
                    st.status_reason = Some(msg.clone());
                    st.updated_ts_ms = now_ms();
                    let _ = self.store.upsert_task(&st);
                    self.store.log_event("ERROR", Some(&st.config.id), &msg);
                }
            }
            let id = st.config.id.clone();
            let stop_flatten = st.stop_flatten;
            self.tasks.insert(
                id,
                TaskRuntime {
                    stored: st,
                    active_cycle: None,
                    mm_syms: HashMap::new(),
                    stop_flatten,
                    last_direction: None,
                    cooldown_until_ms: 0,
                    wear_widen_bps: 0.0,
                    rolling_wear_bps: 0.0,
                    rolling_window_vol_usd: 0.0,
                    today_target_vol_usd: 0.0,
                    today_net_pnl_usd: 0.0,
                    last_note: None,
                },
            );
        }

        // Restore persisted open tracked orders & ownership maps so resting quotes survive restarts
        // and Stopping tasks reliably cancel ONLY their own orders on shared accounts!
        for so in self.store.load_tracked_orders().unwrap_or_default() {
            if let Some(tr) = self.tasks.get_mut(&so.task_id) {
                let owner = OrderOwnership {
                    task_id: so.task_id.clone(),
                    cycle_id: so.cycle_id.clone(),
                    symbol: so.symbol.clone(),
                    side: so.side,
                    is_hedge: so.is_hedge,
                    is_exit: so.is_exit,
                };
                self.owned_orders_by_id
                    .insert((so.venue, so.order_id.clone()), owner.clone());
                if !so.client_order_id.is_empty() {
                    self.owned_orders_by_cloid
                        .insert((so.venue, so.client_order_id.clone()), owner);
                }
                if tr.stored.config.mode == VolMode::SingleVenueMm {
                    let tracked = TrackedOrder {
                        venue: so.venue,
                        symbol: so.symbol.clone(),
                        order_id: so.order_id,
                        client_order_id: so.client_order_id,
                        side: so.side,
                        price: so.price,
                        qty: so.qty,
                        reduce_only: so.reduce_only,
                        is_hedge: so.is_hedge,
                        is_exit: so.is_exit,
                        is_chase_maker: false,
                        placed_ts_ms: so.placed_ts_ms,
                        recorded_filled_qty: so.recorded_filled_qty,
                    };
                    let mm = tr.mm_syms.entry(so.symbol).or_default();
                    if so.pending_confirm {
                        if !mm
                            .pending_confirm_orders
                            .iter()
                            .any(|existing| existing.order_id == tracked.order_id)
                        {
                            mm.pending_confirm_orders.push(tracked);
                        }
                    } else {
                        let prev = match so.side {
                            Side::Buy => mm.bid_order.replace(tracked),
                            Side::Sell => mm.ask_order.replace(tracked),
                        };
                        if let Some(prev_ord) = prev {
                            mm.pending_confirm_orders.push(prev_ord);
                        }
                    }
                }
            }
        }

        // Hot-adopt open cycles from SQLite so hedged OI survives clean restarts
        let open_cycles = self.store.load_open_cycles()?;
        let now = now_ms();
        for mut cyc in open_cycles {
            if cyc.primary_entry_qty <= 1e-12 && cyc.hedge_entry_qty <= 1e-12 {
                // Resting entry that never filled before restart -> mark settled cleanly
                cyc.phase = CyclePhase::Settled;
                cyc.settled_ts_ms = Some(now);
                cyc.close_reason = Some("aborted_unfilled_on_restart".into());
                let _ = self.store.upsert_cycle(&cyc);
                continue;
            }
            if let Some(tr) = self.tasks.get_mut(&cyc.task_id) {
                info!(
                    "[vol-engine] hot-adopting open cycle {} ({} {} phase={:?})",
                    cyc.cycle_id, cyc.symbol, cyc.primary_venue, cyc.phase
                );
                if tr.stored.config.mode == VolMode::SingleVenueMm {
                    let mm = tr.mm_syms.entry(cyc.symbol.clone()).or_default();
                    mm.pos.qty = cyc.primary_open_qty();
                    mm.pos.avg_entry_px = cyc.primary_entry_vwap();
                    mm.pos.open_ts_ms = cyc.started_ts_ms;
                    mm.active_cycle = Some(cyc);
                } else {
                    // If it was mid-quoting-exit on shutdown, active order was cancelled -> resume cleanly
                    let adopted_phase = match cyc.phase {
                        CyclePhase::QuotingEntry => CyclePhase::ChasingHedge,
                        CyclePhase::QuotingExit => CyclePhase::QuotingExit,
                        other => other,
                    };
                    cyc.phase = adopted_phase;
                    tr.last_direction = Some(cyc.primary_side);
                    tr.active_cycle = Some(ActiveCycleState {
                        last_requote_ts_ms: 0,
                        ..ActiveCycleState::new(cyc, None, now)
                    });
                }
            }
        }
        self.refresh_task_stats();
        let _ = self.store.compute_and_write_venue_ledger();
        Ok(())
    }

    /// Bootstrap markets, start venue WS + Binance Leader WS, and run event loop until shutdown.
    pub async fn run(mut self, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        // 1. Load market catalogs from all configured venues
        for (vid, v) in &self.venues {
            match v.load_markets().await {
                Ok(specs) => info!("[vol-engine] loaded {} markets for {}", specs.len(), vid),
                Err(e) => warn!("[vol-engine] load_markets failed for {}: {}", vid, e),
            }
        }

        // 2. Collect per-venue watched symbols (keep Crypto vs US Equity clean!)
        let mut crypto_syms: HashSet<String> = ["ETH", "SOL", "XRP", "BTC"]
            .into_iter()
            .map(String::from)
            .collect();
        let mut equity_syms: HashSet<String> = [
            "SPY", "QQQ", "META", "TSLA", "AMZN", "MSFT", "NVDA", "AAPL", "GOOGL",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        for tr in self.tasks.values() {
            let is_eq = tr.stored.config.asset_class == AssetClass::UsEquity;
            for s in tr.stored.config.canonical_symbols() {
                if is_eq {
                    equity_syms.insert(s);
                } else {
                    crypto_syms.insert(s);
                }
            }
        }
        let crypto_vec: Vec<String> = crypto_syms.iter().cloned().collect();
        let all_arcus_vec: Vec<String> = crypto_syms.union(&equity_syms).cloned().collect();
        let equity_vec: Vec<String> = equity_syms.into_iter().collect();

        // 3. Spawn venue WS tasks & Binance read-only Leader WS (crypto-only!)
        for (vid, v) in &self.venues {
            let v_clone = v.clone();
            let syms = match vid {
                VenueId::Bulk | VenueId::Lighter => crypto_vec.clone(),
                VenueId::LighterRh => equity_vec.clone(),
                VenueId::Arcus | VenueId::PopDex => all_arcus_vec.clone(),
                _ => crypto_vec.clone(),
            };
            let tx = self.event_tx.clone();
            let sd = shutdown.clone();
            tokio::spawn(async move {
                v_clone.start_streams(syms, tx, sd).await;
            });
            info!("[vol-engine] spawned WS stream for {}", vid);
        }
        if let Some(ref leader) = self.binance_leader {
            let l_clone = leader.clone();
            let syms = crypto_vec;
            let tx = self.event_tx.clone();
            let sd = shutdown.clone();
            tokio::spawn(async move {
                l_clone.start_stream(syms, tx, sd).await;
            });
        }

        // 4. Spawn dedicated priority event demuxer so Fill / OrderClosed NEVER queue behind BBO/Leader bursts!
        let (coalesced_market, market_notify) = self.start_event_demux(shutdown.clone());

        // 5. Perform initial reconcile to detect foreign arb/grid positions BEFORE placing a single order!
        self.reconcile_all().await;
        self.publish_snapshot();

        let mut fast_tick = tokio::time::interval(Duration::from_millis(200));
        fast_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut reconcile_tick =
            tokio::time::interval(Duration::from_secs(self.reconcile_interval_secs));
        reconcile_tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        reconcile_tick.tick().await;

        loop {
            // Drain all pending high-priority private/stream events first before anything else
            while let Ok(ev) = self.priority_rx.try_recv() {
                self.handle_event(ev).await;
            }
            tokio::select! {
                biased;
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        info!("[vol-engine] shutdown signal received; cancelling ONLY vol-owned resting orders...");
                        self.graceful_shutdown().await;
                        break;
                    }
                }
                Some(ev) = self.priority_rx.recv() => {
                    self.handle_event(ev).await;
                    while let Ok(more) = self.priority_rx.try_recv() {
                        self.handle_event(more).await;
                    }
                }
                Some(cmd) = self.cmd_rx.recv() => {
                    self.handle_cmd(cmd).await;
                    self.publish_snapshot();
                }
                _ = market_notify.notified() => {
                    let (leaders, bbos) = {
                        let mut g = coalesced_market.lock();
                        (
                            std::mem::take(&mut g.leader_ticks),
                            std::mem::take(&mut g.bbos),
                        )
                    };
                    for (symbol, (mid, bid, ask, ts_ms)) in leaders {
                        self.handle_event(VenueEvent::LeaderTick { symbol, mid, bid, ask, ts_ms }).await;
                    }
                    for ((venue, symbol), bbo) in bbos {
                        self.handle_event(VenueEvent::BboUpdated { venue, symbol, bbo }).await;
                    }
                }
                _ = fast_tick.tick() => {
                    self.on_fast_tick().await;
                }
                _ = reconcile_tick.tick() => {
                    self.reconcile_all().await;
                    self.publish_snapshot();
                }
            }
        }
        Ok(())
    }

    fn start_event_demux(
        &mut self,
        mut shutdown: watch::Receiver<bool>,
    ) -> (Arc<Mutex<CoalescedMarket>>, Arc<Notify>) {
        let mut raw_rx = self.event_rx.take().expect("event demux already running");
        let priority_tx = self.priority_tx.clone();
        let (flush_tx, mut flush_rx) = mpsc::unbounded_channel::<oneshot::Sender<()>>();
        self.flush_tx = Some(flush_tx);
        let market = Arc::new(Mutex::new(CoalescedMarket::default()));
        let notify = Arc::new(Notify::new());
        let result = (market.clone(), notify.clone());
        tokio::spawn(async move {
            let dispatch = |ev| match ev {
                VenueEvent::LeaderTick { symbol, mid, bid, ask, ts_ms } => {
                    market.lock().leader_ticks.insert(symbol, (mid, bid, ask, ts_ms));
                    notify.notify_one();
                }
                VenueEvent::BboUpdated { venue, symbol, bbo } => {
                    market.lock().bbos.insert((venue, symbol), bbo);
                    notify.notify_one();
                }
                private => {
                    let _ = priority_tx.send(private);
                }
            };
            loop {
                tokio::select! {
                    biased;
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() { break; }
                    }
                    Some(ack) = flush_rx.recv() => {
                        // Bound the drain even if market data never stops arriving.
                        for _ in 0..raw_rx.len() {
                            let Ok(ev) = raw_rx.try_recv() else { break };
                            dispatch(ev);
                        }
                        let _ = ack.send(());
                    }
                    ev = raw_rx.recv() => {
                        let Some(ev) = ev else { break };
                        dispatch(ev);
                    }
                }
            }
        });
        result
    }

    /// Process reports already received during cancellation before acknowledging a stop.
    /// A missing report stays pending for venue lookup or manual confirmation.
    async fn flush_received_events(&mut self) {
        if let Some(tx) = &self.flush_tx {
            let (ack, done) = oneshot::channel();
            if tx.send(ack).is_ok() {
                let _ = done.await;
            }
        }
        for _ in 0..self.priority_rx.len() {
            let Ok(ev) = self.priority_rx.try_recv() else { break };
            self.handle_event(ev).await;
        }
        // A directly stepped engine has no background demultiplexer.
        let mut priority = Vec::new();
        let mut market = Vec::new();
        if let Some(ref mut rx) = self.event_rx {
            for _ in 0..rx.len() {
                let Ok(ev) = rx.try_recv() else { break };
                match ev {
                    VenueEvent::LeaderTick { .. } | VenueEvent::BboUpdated { .. } => {
                        market.push(ev);
                    }
                    other => priority.push(other),
                }
            }
        }
        for ev in priority {
            self.handle_event(ev).await;
        }
        for ev in market {
            self.handle_event(ev).await;
        }
    }

    /// Expose a single deterministic step for offline integration tests (no background loops required).
    pub async fn step_once_for_test(&mut self) {
        self.flush_received_events().await;
        while let Ok(cmd) = self.cmd_rx.try_recv() {
            self.handle_cmd(cmd).await;
        }
        self.on_fast_tick().await;
        self.publish_snapshot();
    }

    pub async fn reconcile_all(&mut self) {
        // Reconcile tracked/pending-confirm M5 orders against exchange open orders & authoritative
        // per-order fills FIRST so unconsumed fills after restart are booked as M5 inventory
        // BEFORE `guard.update_venue_snapshot()` classifies remaining positions as foreign!
        self.reconcile_mm_tracked_orders().await;

        let (own_pos, own_oids, own_cloids) = self.collect_vol_ownership();
        let mut leases = HashMap::new();
        for (tid, tr) in &self.tasks {
            if let Some(ref ac) = tr.active_cycle {
                leases.insert((ac.cycle.primary_venue, ac.cycle.symbol.clone()), tid.clone());
                leases.insert((ac.cycle.hedge_venue, ac.cycle.symbol.clone()), tid.clone());
            }
            for (sym, mm) in &tr.mm_syms {
                if mm.pos.qty.abs() > 1e-12
                    || mm.bid_order.is_some()
                    || mm.ask_order.is_some()
                    || !mm.pending_confirm_orders.is_empty()
                {
                    leases.insert((tr.stored.config.primary_venue, sym.clone()), tid.clone());
                }
            }
        }
        self.guard.set_vol_leases(leases);

        let venue_list: Vec<(VenueId, Arc<dyn VolVenue>)> = self
            .venues
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect();

        let watched_syms: Vec<String> = {
            let mut set: HashSet<String> = HashSet::new();
            for tr in self.tasks.values() {
                for s in tr.stored.config.canonical_symbols() {
                    set.insert(s);
                }
            }
            set.into_iter().collect()
        };

        for (vid, venue) in venue_list {
            if !venue.has_credentials() {
                continue;
            }
            match venue.fetch_account_snapshot().await {
                Ok(snap) => {
                    // Lighter has 200+ markets requiring 1 REST call per market -> only query watched task symbols!
                    let open_orders = if matches!(vid, VenueId::Lighter | VenueId::LighterRh) {
                        let mut acc = Vec::new();
                        for sym in &watched_syms {
                            if let Ok(mut os) = venue.fetch_open_orders(Some(sym)).await {
                                acc.append(&mut os);
                            }
                        }
                        acc
                    } else {
                        venue.fetch_open_orders(None).await.unwrap_or_default()
                    };
                    let mark_prices: HashMap<String, f64> = self
                        .bbos
                        .read()
                        .iter()
                        .filter(|((v, _), b)| (*v == vid || *v == VenueId::BinanceF) && b.mid() > 0.0)
                        .map(|((_, s), b)| (s.clone(), b.mid()))
                        .collect();
                    self.guard.update_venue_snapshot(
                        vid,
                        &snap,
                        &open_orders,
                        &mark_prices,
                        &own_pos,
                        &own_oids,
                        &own_cloids,
                    );
                    self.accounts.insert(vid, snap);
                }
                Err(e) => {
                    warn!("[vol-engine] reconcile snapshot failed for {}: {}", vid, e);
                }
            }
        }

        // Check single-leg emergency free margin across all active cycles
        let emer_ratio = self.risk.emergency_free_margin_ratio;
        let mut to_escape = Vec::new();
        for (tid, tr) in &self.tasks {
            if let Some(ref ac) = tr.active_cycle {
                if ac.cycle.phase.has_open_exposure() && ac.cycle.phase != CyclePhase::Escaping {
                    for vid in [ac.cycle.primary_venue, ac.cycle.hedge_venue] {
                        if let Some(acc) = self.accounts.get(&vid) {
                            if acc.equity_usd > 10.0 && acc.free_margin_ratio() < emer_ratio {
                                to_escape.push((tid.clone(), vid, acc.free_margin_ratio()));
                                break;
                            }
                        }
                    }
                }
            } else if tr.stored.config.mode == VolMode::SingleVenueMm
                && tr.stored.status == TaskStatus::Running
                && tr.mm_syms.values().any(|m| m.pos.qty.abs() > 1e-12)
            {
                let vid = tr.stored.config.primary_venue;
                if let Some(acc) = self.accounts.get(&vid) {
                    if acc.equity_usd > 10.0 && acc.free_margin_ratio() < emer_ratio {
                        to_escape.push((tid.clone(), vid, acc.free_margin_ratio()));
                    }
                }
            }
        }
        for (tid, vid, ratio) in to_escape {
            let msg = format!(
                "EMERGENCY free_margin_ratio={:.1}% on {} < {:.1}% -> flattening vol-owned cycle",
                ratio * 100.0,
                vid,
                emer_ratio * 100.0
            );
            error!("[vol-engine] [{}] {}", tid, msg);
            self.store.log_event("ERROR", Some(&tid), &msg);
            if let Some(tr) = self.tasks.get_mut(&tid) {
                tr.stored.status = TaskStatus::HaltedRisk;
                tr.stored.status_reason = Some(msg.clone());
                let _ = self.store.upsert_task(&tr.stored);
                if let Some(ref mut ac) = tr.active_cycle {
                    ac.cycle.phase = CyclePhase::Escaping;
                    ac.cycle.close_reason = Some("emergency_free_margin".into());
                }
            }
            self.notify_telegram("vol.halt_margin", format!("🚨 [刷量风控停机] 任务 {} 已触发 HALTED_RISK\n{}", tid, msg));
        }

        // Record periodic wear snapshot every 60s
        let now = now_ms();
        if now - self.last_wear_snap_ms >= 60_000 {
            self.last_wear_snap_ms = now;
            self.refresh_task_stats();
            let (today_sum, _) = self.compute_summaries();
            let (bulk_oi, arcus_oi, _) = self.compute_active_oi();
            let _ = self.store.record_wear_snapshot(&WearSnapshot {
                ts_ms: now,
                bulk_volume_usd: today_sum.bulk_volume_usd,
                arcus_volume_usd: today_sum.arcus_volume_usd,
                target_volume_usd: today_sum.target_volume_usd,
                active_bulk_oi_usd: bulk_oi,
                active_arcus_oi_usd: arcus_oi,
                net_pnl_usd: today_sum.net_pnl_usd,
                wear_bps: today_sum.wear_bps,
                cpm_usd_per_m: today_sum.cpm_usd_per_m,
            });
            // Persist active holding cycles' accrued funding before flushing venue-ledger.json
            for tr in self.tasks.values() {
                if let Some(ref ac) = tr.active_cycle {
                    if ac.cycle.phase == CyclePhase::Holding {
                        let _ = self.store.upsert_cycle(&ac.cycle);
                    }
                }
            }
            let _ = self.store.compute_and_write_venue_ledger();
        }
    }

    fn collect_vol_ownership(&self) -> (HashMap<(VenueId, String), f64>, HashSet<String>, HashSet<String>) {
        let mut own_pos: HashMap<(VenueId, String), f64> = HashMap::new();
        let mut own_oids: HashSet<String> = HashSet::new();
        let mut own_cloids: HashSet<String> = HashSet::new();
        for tr in self.tasks.values() {
            if let Some(ref ac) = tr.active_cycle {
                let p_q = ac.cycle.primary_open_qty();
                if p_q.abs() > 1e-12 {
                    *own_pos
                        .entry((ac.cycle.primary_venue, ac.cycle.symbol.clone()))
                        .or_insert(0.0) += p_q;
                }
                let h_q = ac.cycle.hedge_open_qty();
                if h_q.abs() > 1e-12 {
                    *own_pos
                        .entry((ac.cycle.hedge_venue, ac.cycle.symbol.clone()))
                        .or_insert(0.0) += h_q;
                }
                if let Some(ref ord) = ac.active_order {
                    own_oids.insert(ord.order_id.clone());
                    own_cloids.insert(ord.client_order_id.clone());
                }
            }
            let pv = tr.stored.config.primary_venue;
            for (sym, mm) in &tr.mm_syms {
                if mm.pos.qty.abs() > 1e-12 {
                    *own_pos.entry((pv, sym.clone())).or_insert(0.0) += mm.pos.qty;
                }
                if let Some(ref o) = mm.bid_order {
                    own_oids.insert(o.order_id.clone());
                    own_cloids.insert(o.client_order_id.clone());
                }
                if let Some(ref o) = mm.ask_order {
                    own_oids.insert(o.order_id.clone());
                    own_cloids.insert(o.client_order_id.clone());
                }
                for o in &mm.pending_confirm_orders {
                    own_oids.insert(o.order_id.clone());
                    own_cloids.insert(o.client_order_id.clone());
                }
            }
        }
        (own_pos, own_oids, own_cloids)
    }

    async fn graceful_shutdown(&mut self) {
        // Cancel ONLY our own active resting entry/exit/chase orders — NEVER cancel foreign orders!
        let mut cancels = Vec::new();
        for tr in self.tasks.values_mut() {
            if let Some(ref mut ac) = tr.active_cycle {
                if let Some(ord) = ac.active_order.take() {
                    cancels.push(ord);
                }
                let _ = self.store.upsert_cycle(&ac.cycle);
            }
            for mm in tr.mm_syms.values_mut() {
                if let Some(ord) = mm.bid_order.take() {
                    cancels.push(ord);
                }
                if let Some(ord) = mm.ask_order.take() {
                    cancels.push(ord);
                }
                if let Some(ref cyc) = mm.active_cycle {
                    let _ = self.store.upsert_cycle(cyc);
                }
            }
            let _ = self.store.upsert_task(&tr.stored);
        }
        if !self.risk.dry_run {
            for ord in cancels {
                if let Some(v) = self.venues.get(&ord.venue) {
                    let _ = v
                        .cancel_order(&ord.symbol, &ord.order_id, Some(&ord.client_order_id))
                        .await;
                }
            }
        }
    }

    async fn handle_cmd(&mut self, cmd: EngineCmd) {
        match cmd {
            EngineCmd::CreateTask {
                config,
                auto_start,
                reply,
            } => {
                let res = self.create_task_inner(config, auto_start);
                let _ = reply.send(res);
            }
            EngineCmd::StartTask { id, reply } => {
                let res = self.set_task_status(&id, TaskStatus::Running, None);
                let _ = reply.send(res);
            }
            EngineCmd::PauseTask { id, reply } => {
                let res = self.pause_task_inner(&id).await;
                let _ = reply.send(res);
            }
            EngineCmd::StopTask {
                id,
                flatten,
                reason,
                reply,
            } => {
                let res = self.stop_task_inner(&id, flatten, reason).await;
                let _ = reply.send(res);
            }
            EngineCmd::UpdateTask { id, config, reply } => {
                let res = self.update_task_inner(&id, config);
                let _ = reply.send(res);
            }
            EngineCmd::DeleteTask { id, reply } => {
                let res = self.delete_task_inner(&id);
                let _ = reply.send(res);
            }
            EngineCmd::ForceReconcile { reply } => {
                self.reconcile_all().await;
                let _ = reply.send(Ok(()));
            }
            EngineCmd::ResolvePendingOrder {
                task_id,
                venue,
                order_id,
                filled_qty,
                avg_px,
                reply,
            } => {
                let res = self
                    .resolve_pending_order_inner(&task_id, venue, &order_id, filled_qty, avg_px)
                    .await;
                let _ = reply.send(res);
            }
        }
    }

    fn create_task_inner(&mut self, mut config: VolTaskConfig, auto_start: bool) -> Result<TaskView> {
        config.symbols = config.canonical_symbols();
        config.validate()?;
        if auto_start {
            self.check_m5_venue_support(&config)?;
        }
        if self.tasks.contains_key(&config.id) {
            return Err(anyhow!("task id '{}' already exists", config.id));
        }
        let now = now_ms();
        let stored = StoredTask {
            config: config.clone(),
            status: if auto_start {
                TaskStatus::Running
            } else {
                TaskStatus::Paused
            },
            status_reason: None,
            cycle_seq: 0,
            created_ts_ms: now,
            updated_ts_ms: now,
            wear_reset_ts_ms: 0,
            stop_flatten: false,
        };
        self.store.upsert_task(&stored)?;
        self.store.log_event(
            "INFO",
            Some(&config.id),
            &format!(
                "Created task '{}' ({:?}: {} <-> {}, symbols={:?})",
                config.name, config.mode, config.primary_venue, config.hedge_venue, config.symbols
            ),
        );
        let tr = TaskRuntime {
            stored,
            active_cycle: None,
            mm_syms: HashMap::new(),
            stop_flatten: false,
            last_direction: None,
            cooldown_until_ms: 0,
            wear_widen_bps: 0.0,
            rolling_wear_bps: 0.0,
            rolling_window_vol_usd: 0.0,
            today_target_vol_usd: 0.0,
            today_net_pnl_usd: 0.0,
            last_note: None,
        };
        let view = Self::make_task_view(&tr, now);
        self.tasks.insert(config.id, tr);
        Ok(view)
    }

    fn set_task_status(
        &mut self,
        id: &str,
        status: TaskStatus,
        reason: Option<String>,
    ) -> Result<TaskView> {
        if status == TaskStatus::Running {
            let cfg = self
                .tasks
                .get(id)
                .ok_or_else(|| anyhow!("task '{id}' not found"))?
                .stored
                .config
                .clone();
            self.check_m5_venue_support(&cfg)?;
        }
        let now = now_ms();
        let tr = self
            .tasks
            .get_mut(id)
            .ok_or_else(|| anyhow!("task '{id}' not found"))?;
        let prev_status = tr.stored.status;
        tr.stored.status = status;
        tr.stored.status_reason = reason.clone();
        tr.stored.updated_ts_ms = now;
        if status == TaskStatus::Running {
            tr.wear_widen_bps = 0.0;
            tr.stop_flatten = false;
            tr.stored.stop_flatten = false;
            // When explicitly resuming a halted task, anchor a fresh rolling-wear evaluation
            // window so old pre-halt cycles don't immediately re-trip HALTED_WEAR (historical
            // cycles still remain in today/all-time attribution and venue-ledger.json!).
            if matches!(prev_status, TaskStatus::HaltedWear | TaskStatus::HaltedRisk) {
                tr.stored.wear_reset_ts_ms = now;
                tr.rolling_wear_bps = 0.0;
                tr.rolling_window_vol_usd = 0.0;
            }
        }
        self.store.upsert_task(&tr.stored)?;
        self.store.log_event(
            "INFO",
            Some(id),
            &format!("Task status -> {} ({:?})", status.as_str(), reason),
        );
        Ok(Self::make_task_view(tr, now))
    }

    async fn pause_task_inner(&mut self, id: &str) -> Result<TaskView> {
        let now = now_ms();
        let cancel_ord = {
            let tr = self
                .tasks
                .get_mut(id)
                .ok_or_else(|| anyhow!("task '{id}' not found"))?;
            tr.stored.status = TaskStatus::Paused;
            tr.stored.status_reason = Some("paused_by_user".into());
            tr.stored.updated_ts_ms = now;
            let _ = self.store.upsert_task(&tr.stored);
            // Cancel unfilled QuotingEntry order; wait for cancel confirm unless sim_mode or no active order
            if let Some(ref mut ac) = tr.active_cycle {
                if ac.cycle.phase == CyclePhase::QuotingEntry && ac.cycle.primary_entry_qty <= 1e-12 {
                    if let Some(ord) = ac.active_order.clone() {
                        ac.flatten_requested = true;
                        ac.entry_cancel_requested_ms.get_or_insert(now);
                        ac.entry_cancel_reason = Some("paused_before_fill".into());
                        if self.sim_mode {
                            ac.active_order = None;
                            ac.cycle.phase = CyclePhase::Settled;
                            ac.cycle.settled_ts_ms = Some(now);
                            ac.cycle.close_reason = Some("paused_before_fill".into());
                            let _ = self.store.upsert_cycle(&ac.cycle);
                            tr.active_cycle = None;
                        }
                        Some(ord)
                    } else {
                        ac.cycle.phase = CyclePhase::Settled;
                        ac.cycle.settled_ts_ms = Some(now);
                        ac.cycle.close_reason = Some("paused_before_fill".into());
                        let _ = self.store.upsert_cycle(&ac.cycle);
                        tr.active_cycle = None;
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(ord) = cancel_ord {
            self.cancel_tracked_order(&ord).await;
        }
        let is_mm = self
            .tasks
            .get(id)
            .map(|t| t.stored.config.mode == VolMode::SingleVenueMm)
            .unwrap_or(false);
        if is_mm {
            self.pause_mm_task_orders(id).await;
        }
        self.store.log_event("INFO", Some(id), "Task paused");
        let tr = self.tasks.get(id).unwrap();
        Ok(Self::make_task_view(tr, now_ms()))
    }

    async fn stop_task_inner(&mut self, id: &str, flatten: bool, reason: String) -> Result<TaskView> {
        let now = now_ms();
        let (cancel_ord, mm_stop_cfg) = {
            let tr = self
                .tasks
                .get_mut(id)
                .ok_or_else(|| anyhow!("task '{id}' not found"))?;
            let is_mm = tr.stored.config.mode == VolMode::SingleVenueMm;
            let has_mm_orders = is_mm
                && tr.mm_syms.values().any(|m| {
                    m.bid_order.is_some()
                        || m.ask_order.is_some()
                        || !m.pending_confirm_orders.is_empty()
                });
            let has_mm_pos = is_mm
                && tr
                    .mm_syms
                    .values()
                    .any(|m| m.pos.qty.abs() > 1e-12);
            tr.stop_flatten = flatten;
            tr.stored.stop_flatten = flatten;
            // For M5:
            // - ALWAYS enter Stopping whenever resting or pending-confirm orders exist (even flatten=false!)
            // - When flatten=true, enter Stopping whenever confirmed task-owned inventory exists.
            // - Never enter Stopping solely to guess ownership of external shared-account positions!
            let needs_stopping = if is_mm {
                has_mm_orders || (flatten && has_mm_pos)
            } else {
                flatten && tr.active_cycle.is_some()
            };
            tr.stored.status = if needs_stopping {
                TaskStatus::Stopping
            } else {
                TaskStatus::Stopped
            };
            tr.stored.status_reason = Some(reason.clone());
            tr.stored.updated_ts_ms = now;
            let _ = self.store.upsert_task(&tr.stored);
            let mm_cfg_opt = if is_mm && needs_stopping {
                Some(tr.stored.config.clone())
            } else {
                None
            };

            let ord_opt = if let Some(ref mut ac) = tr.active_cycle {
                if ac.cycle.phase == CyclePhase::QuotingEntry && ac.cycle.primary_entry_qty <= 1e-12 {
                    if let Some(ord) = ac.active_order.clone() {
                        ac.flatten_requested = true;
                        ac.entry_cancel_requested_ms.get_or_insert(now);
                        ac.entry_cancel_reason = Some(reason.clone());
                        if self.sim_mode {
                            ac.active_order = None;
                            ac.cycle.phase = CyclePhase::Settled;
                            ac.cycle.settled_ts_ms = Some(now);
                            ac.cycle.close_reason = Some(reason.clone());
                            let _ = self.store.upsert_cycle(&ac.cycle);
                            tr.active_cycle = None;
                            tr.stored.status = TaskStatus::Stopped;
                            let _ = self.store.upsert_task(&tr.stored);
                        }
                        Some(ord)
                    } else {
                        ac.cycle.phase = CyclePhase::Settled;
                        ac.cycle.settled_ts_ms = Some(now);
                        ac.cycle.close_reason = Some(reason.clone());
                        let _ = self.store.upsert_cycle(&ac.cycle);
                        tr.active_cycle = None;
                        tr.stored.status = TaskStatus::Stopped;
                        let _ = self.store.upsert_task(&tr.stored);
                        None
                    }
                } else if flatten {
                    ac.flatten_requested = true;
                    ac.cycle.phase = CyclePhase::Escaping;
                    ac.cycle.close_reason = Some(reason.clone());
                    ac.active_order.take()
                } else {
                    None
                }
            } else {
                None
            };
            (ord_opt, mm_cfg_opt)
        };
        if let Some(ord) = cancel_ord {
            self.cancel_tracked_order(&ord).await;
        }
        if let Some(cfg) = mm_stop_cfg {
            // Immediately kick off reliable M5 order cancel (and optional flatten) right away.
            self.tick_mm_flatten_all(id, &cfg, now).await;
            self.flush_received_events().await;
        }
        self.store
            .log_event("WARN", Some(id), &format!("Stop requested (flatten={flatten}): {reason}"));
        let tr = self.tasks.get(id).unwrap();
        Ok(Self::make_task_view(tr, now_ms()))
    }

    fn update_task_inner(&mut self, id: &str, mut config: VolTaskConfig) -> Result<TaskView> {
        config.id = id.to_string();
        config.symbols = config.canonical_symbols();
        config.validate()?;
        let (prev_status, prev_cfg, has_active_exposure) = {
            let existing = self
                .tasks
                .get(id)
                .ok_or_else(|| anyhow!("task '{id}' not found"))?;
            let mm_active = existing.mm_syms.values().any(|m| {
                m.pos.qty.abs() > 1e-12
                    || m.bid_order.is_some()
                    || m.ask_order.is_some()
                    || !m.pending_confirm_orders.is_empty()
            });
            (
                existing.stored.status,
                existing.stored.config.clone(),
                existing.active_cycle.is_some() || mm_active,
            )
        };
        let venue_or_mode_changed = prev_cfg.mode != config.mode
            || prev_cfg.primary_venue != config.primary_venue
            || prev_cfg.hedge_venue != config.hedge_venue;
        if venue_or_mode_changed && has_active_exposure {
            return Err(anyhow!(
                "cannot change venue or mode of task '{id}' while open orders, inventory, or pending-confirm orders exist; stop and reconcile first"
            ));
        }
        if prev_status == TaskStatus::Running {
            self.check_m5_venue_support(&config)?;
        }
        let now = now_ms();
        let tr = self
            .tasks
            .get_mut(id)
            .ok_or_else(|| anyhow!("task '{id}' not found"))?;
        tr.stored.config = config;
        tr.stored.updated_ts_ms = now;
        self.store.upsert_task(&tr.stored)?;
        self.store.log_event("INFO", Some(id), "Task configuration updated");
        Ok(Self::make_task_view(tr, now))
    }

    pub(crate) async fn resolve_pending_order_inner(
        &mut self,
        task_id: &str,
        venue: VenueId,
        order_id: &str,
        filled_qty: f64,
        avg_px: f64,
    ) -> Result<TaskView> {
        if !filled_qty.is_finite() || filled_qty < 0.0 {
            return Err(anyhow!("filled_qty must be a finite non-negative number"));
        }
        if filled_qty > 1e-12 && (!avg_px.is_finite() || avg_px <= 0.0) {
            return Err(anyhow!("avg_px must be > 0 when filled_qty > 0"));
        }
        let found: TrackedOrder = {
            let tr = self
                .tasks
                .get(task_id)
                .ok_or_else(|| anyhow!("task '{task_id}' not found"))?;
            tr.mm_syms
                .values()
                .find_map(|mm| {
                    mm.pending_confirm_orders
                        .iter()
                        .find(|o| o.venue == venue && o.order_id == order_id)
                        .cloned()
                })
                .ok_or_else(|| {
                    anyhow!(
                        "pending_confirm order '{}' on {} not found for task '{}'",
                        order_id,
                        venue,
                        task_id
                    )
                })?
        };
        let dust = Self::qty_step_for(&self.specs, venue, &found.symbol);
        let recorded_store = self
            .store
            .load_order_recorded_fill_qty(venue, order_id)?;
        let already_recorded = found.recorded_filled_qty.max(recorded_store);
        let orig_order_qty = found.qty + found.recorded_filled_qty;
        if filled_qty > orig_order_qty + dust {
            return Err(anyhow!(
                "verified filled_qty ({:.6}) exceeds original order qty ({:.6}) for order '{}'",
                filled_qty,
                orig_order_qty,
                order_id
            ));
        }
        if filled_qty + dust < already_recorded {
            return Err(anyhow!(
                "verified filled_qty ({:.6}) is below already recorded filled qty ({:.6}) for order '{}'",
                filled_qty,
                already_recorded,
                order_id
            ));
        }
        let missing_qty = (filled_qty - already_recorded).max(0.0);
        if missing_qty >= dust {
            let fill = FillEvent {
                venue,
                symbol: found.symbol.clone(),
                trade_id: format!("manual:{venue}:{order_id}:{filled_qty:.8}"),
                order_id: order_id.to_string(),
                client_order_id: (!found.client_order_id.is_empty())
                    .then_some(found.client_order_id.clone()),
                side: found.side,
                price: avg_px,
                qty: missing_qty,
                fee_usd: 0.0,
                is_maker: !found.is_exit,
                ts_ms: now_ms(),
            };
            self.handle_mm_fill_with_source(task_id, fill, true).await?;
        }
        self.clear_mm_pending_confirm(task_id, &found.symbol, venue, order_id);
        self.store.log_event(
            "WARN",
            Some(task_id),
            &format!(
                "Manual resolve pending order {} ({} {}): verified filled_qty={:.6} @ {:.4}",
                order_id, venue, found.symbol, filled_qty, avg_px
            ),
        );
        self.publish_snapshot();
        let tr = self.tasks.get(task_id).unwrap();
        Ok(Self::make_task_view(tr, now_ms()))
    }

    fn delete_task_inner(&mut self, id: &str) -> Result<()> {
        if let Some(tr) = self.tasks.get(id) {
            let has_mm_open = tr.mm_syms.values().any(|m| {
                m.pos.qty.abs() > 1e-12
                    || m.bid_order.is_some()
                    || m.ask_order.is_some()
                    || !m.pending_confirm_orders.is_empty()
            });
            if tr.active_cycle.is_some() || has_mm_open {
                return Err(anyhow!("cannot delete task '{id}' while a cycle or M5 inventory is active; stop & flatten first"));
            }
        }
        self.tasks.remove(id);
        self.store.delete_task(id)?;
        self.store.log_event("INFO", Some(id), "Task deleted");
        Ok(())
    }

    async fn handle_event(&mut self, ev: VenueEvent) {
        match ev {
            VenueEvent::LeaderTick { symbol, mid, ts_ms, .. } => {
                // Drop stale leader ticks (>5s old) so queued ticks never trigger phantom pulls
                let wall_now = now_ms();
                if wall_now - ts_ms > 5_000 {
                    return;
                }
                // Check toxic threshold across tasks watching this symbol (or holding an active cycle on it)
                let min_jump = self
                    .tasks
                    .values()
                    .filter(|t| {
                        t.stored.config.canonical_symbols().iter().any(|s| s == &symbol)
                            || t.active_cycle
                                .as_ref()
                                .map(|ac| ac.cycle.symbol == symbol)
                                .unwrap_or(false)
                    })
                    .map(|t| t.stored.config.toxic_jump_bps)
                    .fold(1.8_f64, f64::min);
                self.toxic.on_leader_tick(&symbol, mid, ts_ms, min_jump);

                // Immediate defensive actions:
                // 0) Mode M5 single-venue MM signal update & sub-10ms toxic pull
                self.on_mm_leader_tick(&symbol, mid, wall_now).await;
                // 1) Pull resting entry/exit quotes on threatened side
                // 2) Check M2 chase adverse escape trigger
                let task_ids: Vec<String> = self.tasks.keys().cloned().collect();
                for tid in task_ids {
                    self.check_leader_defense(&tid, &symbol, mid, wall_now).await;
                }
            }
            VenueEvent::BboUpdated { venue, symbol, bbo } => {
                self.update_basis_and_fx(venue, &symbol, bbo.mid(), bbo.ts_ms);
                self.on_mm_bbo_updated(venue, &symbol, bbo.mid(), bbo.ts_ms);
                // US Equity Mutual Cross-Venue Hard-Pull (Arcus <-> Lighter-RH):
                // Equities have no Binance-F feed, so a >= equity_jump_pull_bps move on EITHER venue triggers toxic defense.
                let eq_tasks: Vec<(String, f64)> = self
                    .tasks
                    .iter()
                    .filter(|(_, t)| {
                        t.stored.config.asset_class == AssetClass::UsEquity
                            && (t.stored.config.primary_venue == venue
                                || t.stored.config.hedge_venue == venue)
                            && t.stored.config.symbols.contains(&symbol)
                    })
                    .map(|(id, t)| (id.clone(), t.stored.config.equity_jump_pull_bps))
                    .collect();
                if !eq_tasks.is_empty() && bbo.is_valid() {
                    let min_jump = eq_tasks
                        .iter()
                        .map(|(_, j)| *j)
                        .fold(4.5_f64, f64::min);
                    self.toxic.on_leader_tick(&symbol, bbo.mid(), bbo.ts_ms, min_jump);
                    for (tid, _) in eq_tasks {
                        self.check_leader_defense(&tid, &symbol, bbo.mid(), bbo.ts_ms)
                            .await;
                    }
                }
            }
            VenueEvent::Fill(fill) => {
                self.handle_fill(fill).await;
            }
            VenueEvent::OrderClosed {
                venue,
                order_id,
                client_order_id,
                status,
                filled_qty,
                ..
            } => {
                let is_filled_status = status.eq_ignore_ascii_case("filled")
                    || status.eq_ignore_ascii_case("FullyFilled");
                for tr in self.tasks.values_mut() {
                    if let Some(ref mut ac) = tr.active_cycle {
                        let matches = ac.active_order.as_ref().map(|o| {
                            o.venue == venue
                                && (o.order_id == order_id
                                    || client_order_id
                                        .as_deref()
                                        .map(|c| c == o.client_order_id)
                                        .unwrap_or(false))
                        }).unwrap_or(false);
                        if matches {
                            if !is_filled_status {
                                ac.active_order = None;
                                if ac.cycle.phase == CyclePhase::QuotingEntry {
                                    ac.entry_order_closed_ms = Some(now_ms());
                                }
                            }
                        }
                    }
                }
                if !is_filled_status {
                    let mut confirmed_clear: Vec<(String, String, VenueId, String)> = Vec::new();
                    let mut need_reconcile: Vec<(String, TrackedOrder)> = Vec::new();
                    for (tid, tr) in &mut self.tasks {
                        for (sym, mm) in &mut tr.mm_syms {
                            let dust = Self::qty_step_for(&self.specs, venue, sym);
                            // Check resting bid/ask slots
                            for slot in [&mut mm.bid_order, &mut mm.ask_order] {
                                let matched = slot
                                    .as_ref()
                                    .map(|o| {
                                        o.venue == venue
                                            && (o.order_id == order_id
                                                || client_order_id
                                                    .as_deref()
                                                    .map(|c| !c.is_empty() && c == o.client_order_id)
                                                    .unwrap_or(false))
                                    })
                                    .unwrap_or(false);
                                if matched {
                                    if let Some(ord) = slot.take() {
                                        if let Some(fq) = filled_qty {
                                            if (fq - ord.recorded_filled_qty).abs() <= dust {
                                                confirmed_clear.push((
                                                    tid.clone(),
                                                    sym.clone(),
                                                    ord.venue,
                                                    ord.order_id,
                                                ));
                                                continue;
                                            }
                                        }
                                        need_reconcile.push((tid.clone(), ord));
                                    }
                                }
                            }
                            // Also check orders already in `pending_confirm_orders` (#04g):
                            // an authoritative WS terminal OrderClosed with `filled_qty == recorded_filled_qty`
                            // (e.g. 0-fill cancel!) confirms zero missing fills and unblocks repricing/stop!
                            let mut idx_to_clear: Vec<String> = Vec::new();
                            for ord in &mm.pending_confirm_orders {
                                let matched = ord.venue == venue
                                    && (ord.order_id == order_id
                                        || client_order_id
                                            .as_deref()
                                            .map(|c| !c.is_empty() && c == ord.client_order_id)
                                            .unwrap_or(false));
                                if matched {
                                    if let Some(fq) = filled_qty {
                                        if (fq - ord.recorded_filled_qty).abs() <= dust {
                                            idx_to_clear.push(ord.order_id.clone());
                                        }
                                    }
                                }
                            }
                            for oid in idx_to_clear {
                                confirmed_clear.push((tid.clone(), sym.clone(), venue, oid));
                            }
                        }
                    }
                    for (tid, sym, v, oid) in confirmed_clear {
                        self.clear_mm_pending_confirm(&tid, &sym, v, &oid);
                    }
                    for (tid, ord) in need_reconcile {
                        self.reconcile_closed_mm_order(&tid, &ord).await;
                    }
                }
            }
            VenueEvent::StreamDown { venue, reason } => {
                warn!("[vol-engine] venue {} stream down: {}", venue, reason);
                self.store
                    .log_event("WARN", None, &format!("{} WS disconnected: {}", venue, reason));
            }
            VenueEvent::StreamUp(venue) => {
                info!("[vol-engine] venue {} stream up", venue);
            }
        }
    }

    fn update_basis_and_fx(&mut self, updated_venue: VenueId, symbol: &str, mid: f64, ts_ms: i64) {
        if !(mid > 0.0) {
            return;
        }
        let bbos = self.bbos.read();
        // Update USDG/USDC FX tracker whenever Arcus/Bulk/PopDex and LighterRh both have ticks
        if updated_venue == VenueId::LighterRh {
            for ref_v in [VenueId::Arcus, VenueId::Bulk, VenueId::PopDex] {
                if let Some(usdc_b) = bbos.get(&(ref_v, symbol.to_string())) {
                    if usdc_b.is_valid() {
                        self.usdg_fx.update(symbol, usdc_b.mid(), mid, ts_ms);
                        break;
                    }
                }
            }
        } else if matches!(updated_venue, VenueId::Arcus | VenueId::Bulk | VenueId::PopDex) {
            if let Some(rh_b) = bbos.get(&(VenueId::LighterRh, symbol.to_string())) {
                if rh_b.is_valid() {
                    self.usdg_fx.update(symbol, mid, rh_b.mid(), ts_ms);
                }
            }
        }

        // Update basis EWMA for any active task pair touching this venue & symbol (deduped)
        let mut pairs: Vec<(VenueId, VenueId)> = Vec::new();
        for t in self.tasks.values() {
            let cfg = &t.stored.config;
            let touches_venue = cfg.primary_venue == updated_venue || cfg.hedge_venue == updated_venue;
            if !touches_venue {
                continue;
            }
            let touches_symbol = cfg.canonical_symbols().iter().any(|s| s == symbol)
                || t.active_cycle
                    .as_ref()
                    .map(|ac| ac.cycle.symbol == symbol)
                    .unwrap_or(false);
            if touches_symbol {
                let pair = (cfg.primary_venue, cfg.hedge_venue);
                if !pairs.contains(&pair) {
                    pairs.push(pair);
                }
            }
        }
        for (pv, hv) in pairs {
            if let (Some(pb), Some(hb)) = (
                bbos.get(&(pv, symbol.to_string())),
                bbos.get(&(hv, symbol.to_string())),
            ) {
                if pb.is_valid()
                    && hb.is_valid()
                    && (ts_ms - pb.ts_ms) <= 60_000
                    && (ts_ms - hb.ts_ms) <= 60_000
                {
                    let entry = self
                        .basis_map
                        .entry((pv, hv, symbol.to_string()))
                        .or_insert_with(|| DualEwmaBasis::new(60.0, 600.0));
                    entry.update(pb.mid(), hb.mid(), ts_ms);
                }
            }
        }
    }

    /// Persistent cross-venue equilibrium basis `(primary_mid / hedge_mid - 1) * 1e4` in bps.
    /// Uses per-pair `DualEwmaBasis` once warm (captures both persistent structural basis and
    /// USDG/USDT FX without double-counting), falling back to cross-sectional USDG/USDC FX.
    fn effective_pair_basis_bps_from(
        basis_map: &HashMap<(VenueId, VenueId, String), DualEwmaBasis>,
        usdg_fx: &UsdgFxTracker,
        pv: VenueId,
        hv: VenueId,
        symbol: &str,
        now: i64,
    ) -> f64 {
        if let Some(tracker) = basis_map.get(&(pv, hv, symbol.to_string())) {
            if let Some(eq) = tracker.persistent_basis_bps(now) {
                return eq;
            }
        }
        let fx = usdg_fx.stable_fx_bps(now);
        if hv.is_usdg_collateral() && !pv.is_usdg_collateral() {
            fx
        } else if pv.is_usdg_collateral() && !hv.is_usdg_collateral() {
            -fx
        } else {
            0.0
        }
    }

    fn effective_pair_basis_bps(
        &self,
        pv: VenueId,
        hv: VenueId,
        symbol: &str,
        now: i64,
    ) -> f64 {
        Self::effective_pair_basis_bps_from(&self.basis_map, &self.usdg_fx, pv, hv, symbol, now)
    }

    pub(crate) fn candidate_conflict(
        &self,
        task_id: &str,
        pv: VenueId,
        hv: VenueId,
        symbol: &str,
    ) -> Option<String> {
        // Immediate intra-engine lease check so two tasks inside perp-vol-rs can NEVER
        // simultaneously trade the same (venue, symbol) even between 15s reconcile ticks!
        for (other_id, other) in &self.tasks {
            if other_id == task_id {
                continue;
            }
            if let Some(ref ac) = other.active_cycle {
                if ac.cycle.symbol == symbol
                    && (ac.cycle.primary_venue == pv
                        || ac.cycle.primary_venue == hv
                        || ac.cycle.hedge_venue == pv
                        || ac.cycle.hedge_venue == hv)
                {
                    return Some(format!("active_vol_task:{other_id}"));
                }
            }
            if let Some(mm) = other.mm_syms.get(symbol) {
                let ov = other.stored.config.primary_venue;
                if (ov == pv || ov == hv)
                    && (mm.pos.qty.abs() > 1e-12
                        || mm.bid_order.is_some()
                        || mm.ask_order.is_some())
                {
                    return Some(format!("active_mm_task:{other_id}"));
                }
            }
        }
        self.guard
            .check_pair_conflict(task_id, pv, hv, symbol)
            .or_else(|| {
                if !self.sim_mode
                    && is_tradfi_metal_symbol(symbol)
                    && is_tradfi_metal_weekend_closed()
                {
                    Some("tradfi_weekend_closed".into())
                } else {
                    None
                }
            })
    }

    async fn check_leader_defense(&mut self, task_id: &str, symbol: &str, leader_mid: f64, now: i64) {
        let action = {
            let Some(tr) = self.tasks.get_mut(task_id) else {
                return;
            };
            let Some(ref mut ac) = tr.active_cycle else {
                return;
            };
            if ac.cycle.symbol != symbol {
                return;
            }

            // 1. Toxic pull for resting entry/exit quotes
            if matches!(ac.cycle.phase, CyclePhase::QuotingEntry | CyclePhase::QuotingExit) {
                if ac.cycle.phase == CyclePhase::QuotingEntry && ac.entry_cancel_requested_ms.is_some() {
                    None
                } else if let Some(ref ord) = ac.active_order {
                    let fair_pull = ac.cycle.phase == CyclePhase::QuotingEntry
                        && tr.stored.config.entry_fair_pull_bps > 0.0
                        && ac
                            .entry_leader_mid
                            .filter(|m| *m > 0.0)
                            .map(|ref_mid| {
                                let adv_bps = ((leader_mid / ref_mid) - 1.0)
                                    * 10_000.0
                                    * (-ord.side.sign());
                                adv_bps >= tr.stored.config.entry_fair_pull_bps
                            })
                            .unwrap_or(false);
                    if self.toxic.is_side_toxic(symbol, ord.side, now) || fair_pull {
                        let pull_reason = if fair_pull {
                            "entry_fair_pull_aborted"
                        } else {
                            "toxic_pull_aborted"
                        };
                        if ac.cycle.phase == CyclePhase::QuotingEntry && ac.cycle.primary_entry_qty <= 1e-12 {
                            let o = ord.clone();
                            ac.entry_cancel_requested_ms = Some(now);
                            ac.entry_cancel_reason = Some(pull_reason.into());
                            if self.sim_mode {
                                ac.active_order = None;
                                ac.cycle.phase = CyclePhase::Settled;
                                ac.cycle.settled_ts_ms = Some(now);
                                ac.cycle.close_reason = Some(pull_reason.into());
                                let _ = self.store.upsert_cycle(&ac.cycle);
                                tr.active_cycle = None;
                            }
                            Some(("pull", o, 0.0, Side::Buy, false))
                        } else {
                            let o = ac.active_order.take().unwrap();
                            Some(("pull", o, 0.0, Side::Buy, false))
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else if matches!(
                ac.cycle.phase,
                CyclePhase::ChasingHedge | CyclePhase::ChasingExitHedge
            ) {
                // 2. Chase adverse escape check!
                if now_ms() < ac.next_hedge_retry_ms {
                    None
                } else if let Some(start_mid) = ac.chase_start_leader_mid.filter(|m| *m > 0.0) {
                    let is_exit = ac.cycle.phase == CyclePhase::ChasingExitHedge;
                    let hedge_side = if is_exit {
                        ac.cycle.primary_side
                    } else {
                        ac.cycle.primary_side.opposite()
                    };
                    // Buying hedge suffers if leader jumps UP; Selling hedge suffers if leader drops DOWN
                    let adverse_bps = ((leader_mid / start_mid) - 1.0) * 10_000.0 * hedge_side.sign();
                    if adverse_bps >= tr.stored.config.chase_adverse_bps {
                        let p_dust = Self::qty_step_for(
                            &self.specs,
                            ac.cycle.primary_venue,
                            &ac.cycle.symbol,
                        );
                        let rem = Self::remaining_hedge_qty(&ac.cycle, is_exit, p_dust);
                        let ord = ac.active_order.take();
                        if let Some(o) = ord {
                            ac.cycle.chase_escape_count += 1;
                            // Force immediate IOC mode once cancel settles
                            ac.chase_started_ts_ms = Some(0);
                            Some(("chase_escape", o, rem, hedge_side, is_exit))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some((kind, ord, rem_qty, hedge_side, is_exit)) = action {
            self.cancel_tracked_order(&ord).await;
            if kind == "pull" {
                info!("[vol-engine] [{}] toxic hard-pull {} {:?}", task_id, symbol, ord.side);
            } else if kind == "chase_escape" && rem_qty > 1e-12 {
                if self.sim_mode {
                    warn!(
                        "[vol-engine] [{}] leader adverse escape during chase ({} {:?} qty={:.6}) -> firing IOC",
                        task_id, symbol, hedge_side, rem_qty
                    );
                    self.fire_hedge_ioc(task_id, rem_qty, hedge_side, is_exit).await;
                } else {
                    // Wait CHASE_CANCEL_GRACE_MS so any in-flight fill on the cancelled PostOnly
                    // arrives over WS before drive_hedge_step fires IOC (prevents double-hedge!).
                    warn!(
                        "[vol-engine] [{}] leader adverse escape during chase ({} {:?} qty={:.6}) -> cancelled chase, arming IOC after {}ms grace",
                        task_id, symbol, hedge_side, rem_qty, CHASE_CANCEL_GRACE_MS
                    );
                    if let Some(tr) = self.tasks.get_mut(task_id) {
                        if let Some(ref mut ac) = tr.active_cycle {
                            ac.next_hedge_retry_ms =
                                ac.next_hedge_retry_ms.max(now_ms() + CHASE_CANCEL_GRACE_MS);
                        }
                    }
                }
            }
        }
    }

    pub(crate) fn register_owned_order(
        &mut self,
        venue: VenueId,
        order_id: Option<&str>,
        cloids: &[&str],
        owner: OrderOwnership,
    ) {
        if self.owned_orders_by_id.len() > 4096 {
            self.owned_orders_by_id.clear();
        }
        if self.owned_orders_by_cloid.len() > 4096 {
            self.owned_orders_by_cloid.clear();
        }
        if let Some(oid) = order_id.filter(|s| !s.is_empty()) {
            self.owned_orders_by_id
                .insert((venue, oid.to_string()), owner.clone());
        }
        for &cid in cloids {
            if !cid.is_empty() {
                self.owned_orders_by_cloid
                    .insert((venue, cid.to_string()), owner.clone());
            }
        }
    }

    // A venue can send a trade with only the client ID. Resolve it before deduplication,
    // including provisional fills whose resting/pending slots have already been cleared.
    fn resolve_mm_trade(&self, fill: &FillEvent) -> Result<Option<(String, String)>> {
        let mut found = self.store.covered_order(fill)?;
        if fill.order_id.is_empty() {
            let Some(cid) = fill.client_order_id.as_deref().filter(|c| !c.is_empty()) else {
                return Ok(None);
            };
            for (tid, task) in &self.tasks {
                let Some(mm) = task.mm_syms.get(&fill.symbol) else { continue };
                for ord in mm.bid_order.iter().chain(&mm.ask_order).chain(&mm.pending_confirm_orders) {
                    if ord.venue == fill.venue && ord.side == fill.side && ord.client_order_id == cid {
                        let matched = (tid.clone(), ord.order_id.clone());
                        if found.as_ref().is_some_and(|prev| *prev != matched) {
                            anyhow::bail!("ambiguous M5 client order id {cid}");
                        }
                        found = Some(matched);
                    }
                }
            }
        }
        Ok(found)
    }

    async fn handle_fill(&mut self, mut fill: FillEvent) {
        // Match strictly against vol-owned orders so foreign arb/grid fills are NEVER ingested!
        let owner_match = self
            .owned_orders_by_id
            .get(&(fill.venue, fill.order_id.clone()))
            .cloned()
            .or_else(|| {
                fill.client_order_id.as_ref().and_then(|c| {
                    self.owned_orders_by_cloid
                        .get(&(fill.venue, c.clone()))
                        .cloned()
                })
            });

        if owner_match.is_none() || (fill.order_id.is_empty()
            && owner_match.as_ref().is_some_and(|o| o.cycle_id.starts_with("mm:")))
        {
            match self.resolve_mm_trade(&fill) {
                Ok(Some((tid, oid))) => {
                    fill.order_id = oid;
                    if let Err(err) = self.handle_mm_fill_with_source(&tid, fill, false).await {
                        error!("[vol-mm] [{tid}] could not persist recovered fill: {err}");
                    }
                    return;
                }
                Err(err) => {
                    error!("[vol-mm] cannot resolve trade {}: {err}", fill.trade_id);
                    return;
                }
                Ok(None) => {}
            }
        }
        let Some(owner) = owner_match else {
            // Buffer briefly in case WS beat HTTP place_limit ACK (especially on Bulk / Lighter)
            let now = now_ms();
            self.unmatched_recent_fills.push_back((now, fill));
            while let Some((t, _)) = self.unmatched_recent_fills.front() {
                if now - *t > 15_000 {
                    self.unmatched_recent_fills.pop_front();
                } else {
                    break;
                }
            }
            return;
        };

        if owner.symbol != fill.symbol || owner.side != fill.side {
            error!(
                "[vol-engine] [{}] fill mismatch for cycle {}: expected {} {:?} got {} {:?} (oid={}) -> ignoring",
                owner.task_id, owner.cycle_id, owner.symbol, owner.side, fill.symbol, fill.side, fill.order_id
            );
            return;
        }

        let task_id = owner.task_id.clone();
        if owner.cycle_id.starts_with("mm:") {
            if let Err(err) = self.handle_mm_fill_with_source(&task_id, fill, false).await {
                error!("[vol-mm] [{task_id}] could not persist fill: {err}");
            }
            return;
        }
        let is_hedge = owner.is_hedge;
        let is_exit = owner.is_exit;

        // Verify active_cycle matches owner.cycle_id & symbol — NEVER attribute a stale fill to a newer cycle!
        let cycle_matches_active = self
            .tasks
            .get(&task_id)
            .and_then(|tr| tr.active_cycle.as_ref())
            .map(|ac| ac.cycle.cycle_id == owner.cycle_id && ac.cycle.symbol == fill.symbol)
            .unwrap_or(false);

        if !cycle_matches_active {
            let inserted = self
                .store
                .insert_fill_idempotent(&task_id, &owner.cycle_id, &fill)
                .unwrap_or(true);
            if !inserted {
                return;
            }
            let msg = format!(
                "LATE/ORPHAN FILL for closed cycle {} ({} {} {:?} qty={:.6} @ {:.4}, is_exit={}) -> protective reduce-only IOC flatten",
                owner.cycle_id, fill.venue, fill.symbol, fill.side, fill.qty, fill.price, is_exit
            );
            error!("[vol-engine] [{}] {}", task_id, msg);
            self.store.log_event("ERROR", Some(&task_id), &msg);
            if !is_exit {
                self.flatten_orphan_fill(&owner, &fill).await;
            }
            return;
        }

        let next_action = {
            let Some(tr) = self.tasks.get_mut(&task_id) else {
                return;
            };
            let Some(ref mut ac) = tr.active_cycle else {
                return;
            };
            let inserted = self
                .store
                .insert_fill_idempotent(&task_id, &ac.cycle.cycle_id, &fill)
                .unwrap_or(true);
            if !inserted {
                return;
            }

            let notional = fill.price * fill.qty;
            if !is_hedge && !is_exit {
                // Primary Entry fill (also safely catches fills that beat a pending entry cancel!)
                ac.entry_cancel_requested_ms = None;
                ac.entry_cancel_reason = None;
                ac.entry_order_closed_ms = None;
                ac.cycle.primary_entry_qty += fill.qty;
                ac.cycle.primary_entry_notional += notional;
                ac.cycle.primary_fee_usd += fill.fee_usd;
                self.stale_quotes.record_fill(fill.venue, &fill.symbol);
                self.markout.record_fill(
                    ac.cycle.cycle_id.clone(),
                    fill.venue,
                    fill.symbol.clone(),
                    fill.side,
                    fill.price,
                    fill.ts_ms,
                );
                // Clear active order once fully filled
                let rem_ord = ac.cycle.target_qty - ac.cycle.primary_entry_qty;
                let leftover_entry = if rem_ord <= ac.cycle.target_qty * 0.02 {
                    ac.active_order = None;
                    None
                } else {
                    // Cancel remaining partial entry order so we hedge the exact filled qty cleanly
                    ac.active_order.take()
                };
                if ac.flatten_requested || tr.stored.status != TaskStatus::Running {
                    ac.cycle.phase = CyclePhase::Escaping;
                    if ac.cycle.close_reason.is_none() {
                        ac.cycle.close_reason = Some("filled_during_cancel_flatten".into());
                    }
                    let _ = self.store.upsert_cycle(&ac.cycle);
                    Some((leftover_entry, false, false))
                } else {
                    ac.cycle.phase = CyclePhase::ChasingHedge;
                    ac.chase_started_ts_ms = Some(now_ms());
                    ac.chase_start_leader_mid =
                        Self::leader_or_hedge_mid(&self.bbos, &ac.cycle.symbol, ac.cycle.hedge_venue);
                    let _ = self.store.upsert_cycle(&ac.cycle);
                    Some((leftover_entry, true, false))
                }
            } else if is_hedge && !is_exit {
                // Hedge Entry fill
                ac.consecutive_hedge_errors = 0;
                ac.next_hedge_retry_ms = 0;
                ac.cycle.hedge_entry_qty += fill.qty;
                ac.cycle.hedge_entry_notional += notional;
                ac.cycle.hedge_fee_usd += fill.fee_usd;
                if fill.is_maker {
                    ac.cycle.entry_hedge_was_maker = true;
                }
                let unhedged = (ac.cycle.primary_entry_qty - ac.cycle.hedge_entry_qty).max(0.0);
                let over_hedged = ac.cycle.hedge_entry_qty - ac.cycle.primary_entry_qty;
                let dust = Self::qty_step_for(&self.specs, ac.cycle.hedge_venue, &ac.cycle.symbol);
                if over_hedged >= dust {
                    let msg = format!(
                        "OVER-HEDGE detected on {} {} (hedge={:.6} > primary={:.6}) -> flattening cycle",
                        ac.cycle.hedge_venue,
                        ac.cycle.symbol,
                        ac.cycle.hedge_entry_qty,
                        ac.cycle.primary_entry_qty
                    );
                    error!("[vol-engine] [{}] {}", task_id, msg);
                    self.store.log_event("ERROR", Some(&task_id), &msg);
                    ac.active_order = None;
                    ac.chase_started_ts_ms = None;
                    ac.flatten_requested = true;
                    ac.cycle.phase = CyclePhase::Escaping;
                    ac.cycle.close_reason = Some("over_hedge_escape".into());
                    ac.cycle.recompute_attribution(Some(fill.price));
                    let _ = self.store.upsert_cycle(&ac.cycle);
                } else if unhedged < dust {
                    ac.active_order = None;
                    ac.chase_started_ts_ms = None;
                    ac.cycle.entered_ts_ms = Some(now_ms());
                    ac.last_funding_ts_ms = now_ms();
                    ac.cycle.phase = if ac.flatten_requested {
                        CyclePhase::Escaping
                    } else {
                        CyclePhase::Holding
                    };
                    ac.cycle.recompute_attribution(Some(fill.price));
                    let _ = self.store.upsert_cycle(&ac.cycle);
                    info!(
                        "[vol-engine] [{}] cycle {} HEDGED -> HOLDING (sym={} qty={:.5} basis={:.2}bp maker_hedge={})",
                        task_id,
                        ac.cycle.cycle_id,
                        ac.cycle.symbol,
                        ac.cycle.primary_entry_qty,
                        ac.cycle.entry_basis_bps,
                        ac.cycle.entry_hedge_was_maker
                    );
                }
                None
            } else if !is_hedge && is_exit {
                // Primary Exit fill
                ac.consecutive_escape_errors = 0;
                ac.next_escape_retry_ms = 0;
                ac.cycle.primary_exit_qty += fill.qty;
                ac.cycle.primary_exit_notional += notional;
                ac.cycle.primary_fee_usd += fill.fee_usd;
                let p_open = (ac.cycle.primary_entry_qty - ac.cycle.primary_exit_qty).max(0.0);
                let h_open = (ac.cycle.hedge_entry_qty - ac.cycle.hedge_exit_qty).max(0.0);
                let p_dust = Self::qty_step_for(&self.specs, ac.cycle.primary_venue, &ac.cycle.symbol);
                let h_dust = Self::qty_step_for(&self.specs, ac.cycle.hedge_venue, &ac.cycle.symbol);
                let leftover_exit = if p_open < p_dust {
                    ac.active_order = None;
                    None
                } else {
                    ac.active_order.take()
                };
                if p_open < p_dust && h_open < h_dust {
                    // Both primary and hedge legs are flat -> settle cycle cleanly!
                    let was_escaping = ac.cycle.phase == CyclePhase::Escaping;
                    ac.active_order = None;
                    ac.cycle.phase = CyclePhase::Settled;
                    ac.cycle.settled_ts_ms = Some(now_ms());
                    if ac.cycle.close_reason.is_none() {
                        ac.cycle.close_reason = Some(
                            if was_escaping {
                                "escaped_flat"
                            } else {
                                "completed"
                            }
                            .into(),
                        );
                    }
                    ac.cycle.recompute_attribution(None);
                    let settled = ac.cycle.clone();
                    let _ = self.store.upsert_cycle(&settled);
                    let cd_secs = self
                        .rng
                        .range_u64(tr.stored.config.cooldown_min_secs, tr.stored.config.cooldown_max_secs);
                    tr.cooldown_until_ms = now_ms() + (cd_secs as i64) * 1000;
                    tr.active_cycle = None;
                    if tr.stored.status == TaskStatus::Stopping {
                        tr.stored.status = TaskStatus::Stopped;
                        let _ = self.store.upsert_task(&tr.stored);
                    }
                    info!(
                        "[vol-engine] [{}] cycle {} SETTLED (primary exit finished): net=${:+.4} reason={:?}",
                        task_id, settled.cycle_id, settled.net_pnl_usd, settled.close_reason
                    );
                    None
                } else if ac.cycle.phase != CyclePhase::Escaping {
                    ac.cycle.phase = CyclePhase::ChasingExitHedge;
                    ac.chase_started_ts_ms = Some(now_ms());
                    ac.chase_start_leader_mid =
                        Self::leader_or_hedge_mid(&self.bbos, &ac.cycle.symbol, ac.cycle.hedge_venue);
                    let _ = self.store.upsert_cycle(&ac.cycle);
                    Some((leftover_exit, true, true))
                } else {
                    let _ = self.store.upsert_cycle(&ac.cycle);
                    Some((leftover_exit, false, true))
                }
            } else {
                // Hedge Exit fill
                ac.consecutive_hedge_errors = 0;
                ac.next_hedge_retry_ms = 0;
                ac.consecutive_escape_errors = 0;
                ac.next_escape_retry_ms = 0;
                ac.cycle.hedge_exit_qty += fill.qty;
                ac.cycle.hedge_exit_notional += notional;
                ac.cycle.hedge_fee_usd += fill.fee_usd;
                if fill.is_maker {
                    ac.cycle.exit_hedge_was_maker = true;
                }
                let p_open = (ac.cycle.primary_entry_qty - ac.cycle.primary_exit_qty).max(0.0);
                let h_open = (ac.cycle.hedge_entry_qty - ac.cycle.hedge_exit_qty).max(0.0);
                let p_dust = Self::qty_step_for(&self.specs, ac.cycle.primary_venue, &ac.cycle.symbol);
                let h_dust = Self::qty_step_for(&self.specs, ac.cycle.hedge_venue, &ac.cycle.symbol);
                let rem_exit_hedge = Self::remaining_hedge_qty(&ac.cycle, true, p_dust);
                if p_open < p_dust && h_open < h_dust {
                    ac.active_order = None;
                    ac.cycle.phase = CyclePhase::Settled;
                    ac.cycle.settled_ts_ms = Some(now_ms());
                    if ac.cycle.close_reason.is_none() {
                        ac.cycle.close_reason = Some("completed".into());
                    }
                    ac.cycle.recompute_attribution(None);
                    let settled = ac.cycle.clone();
                    let _ = self.store.upsert_cycle(&settled);
                    let cd_secs = self
                        .rng
                        .range_u64(tr.stored.config.cooldown_min_secs, tr.stored.config.cooldown_max_secs);
                    tr.cooldown_until_ms = now_ms() + (cd_secs as i64) * 1000;
                    tr.active_cycle = None;
                    if tr.stored.status == TaskStatus::Stopping {
                        tr.stored.status = TaskStatus::Stopped;
                        let _ = self.store.upsert_task(&tr.stored);
                    }
                    info!(
                        "[vol-engine] [{}] cycle {} SETTLED: vol=${:.1} net=${:+.4} wear={:.2}bp (CPM=${:.0}/1M)",
                        task_id,
                        settled.cycle_id,
                        settled.target_volume_usd,
                        settled.net_pnl_usd,
                        settled.wear_bps,
                        settled.cpm_usd_per_m
                    );
                    self.store.log_event(
                        "INFO",
                        Some(&task_id),
                        &format!(
                            "Cycle {} settled ({}) | vol=${:.0} net=${:+.3} wear={:.2}bp",
                            settled.cycle_id,
                            settled.symbol,
                            settled.target_volume_usd,
                            settled.net_pnl_usd,
                            settled.wear_bps
                        ),
                    );
                } else if rem_exit_hedge < h_dust
                    && p_open >= p_dust
                    && ac.cycle.phase != CyclePhase::Escaping
                {
                    // Exited primary portion is fully hedged while primary still has open qty -> resume QuotingExit!
                    ac.active_order = None;
                    ac.cycle.phase = CyclePhase::QuotingExit;
                    let _ = self.store.upsert_cycle(&ac.cycle);
                } else {
                    // Always persist partial hedge exit fills immediately so venue-ledger.json
                    // reflects realized cashflow in lockstep with live foreign_upnl!
                    let _ = self.store.upsert_cycle(&ac.cycle);
                }
                None
            }
        };

        if let Some((leftover, trigger_hedge, is_exit_hedge)) = next_action {
            if let Some(ord) = leftover {
                self.cancel_tracked_order(&ord).await;
            }
            if trigger_hedge {
                self.drive_hedge_step(&task_id, is_exit_hedge).await;
            }
        }
        self.refresh_task_stats();
        let _ = self.store.compute_and_write_venue_ledger();
    }

    async fn flatten_orphan_fill(&mut self, owner: &OrderOwnership, fill: &FillEvent) {
        if self.risk.dry_run {
            return;
        }
        let Some(v) = self.venues.get(&fill.venue).cloned() else {
            return;
        };
        let spec = self.specs.read().get(&(fill.venue, fill.symbol.clone())).cloned();
        let bbo = self.bbos.read().get(&(fill.venue, fill.symbol.clone())).copied();
        let slip = self
            .tasks
            .get(&owner.task_id)
            .map(|t| t.stored.config.ioc_slippage_bps * 1.5)
            .unwrap_or(35.0);
        let close_side = fill.side.opposite();
        let px = match (spec.as_ref(), bbo.as_ref()) {
            (Some(s), Some(b)) if b.is_valid() => compute_ioc_price(s, b, close_side, slip),
            _ => {
                if close_side == Side::Buy {
                    fill.price * (1.0 + slip / 10_000.0)
                } else {
                    fill.price * (1.0 - slip / 10_000.0)
                }
            }
        };
        let cloid = make_vol_cloid(&owner.task_id, now_ms(), "of");
        let out = v
            .place_limit(PlaceLimitReq {
                symbol: fill.symbol.clone(),
                side: close_side,
                price: px,
                qty: fill.qty,
                policy: OrderPolicy::Ioc,
                reduce_only: true,
                client_order_id: cloid,
            })
            .await;
        if out.accepted {
            warn!(
                "[vol-engine] [{}] orphan fill flatten IOC accepted ({} {} {:?} qty={:.6} @ {:.4}, oid={:?})",
                owner.task_id, fill.venue, fill.symbol, close_side, fill.qty, px, out.order_id
            );
        } else {
            let err_msg = format!(
                "ORPHAN FILL FLATTEN FAILED ({} {} {:?} qty={:.6}): {:?}",
                fill.venue, fill.symbol, close_side, fill.qty, out.error
            );
            error!("[vol-engine] [{}] {}", owner.task_id, err_msg);
            self.store.log_event("ERROR", Some(&owner.task_id), &err_msg);
            if let Some(tr) = self.tasks.get_mut(&owner.task_id) {
                tr.stored.status = TaskStatus::HaltedRisk;
                tr.stored.status_reason = Some(err_msg.clone());
                let _ = self.store.upsert_task(&tr.stored);
            }
            self.notify_telegram(
                "vol.halt_orphan",
                format!(
                    "🚨 [刷量孤儿单停机] 任务 {} 已触发 HALTED_RISK\n{}",
                    owner.task_id, err_msg
                ),
            );
        }
    }

    async fn on_fast_tick(&mut self) {
        let now = now_ms();
        if Self::cst_today_start_ms() != self.cached_summaries_day_ms {
            self.refresh_task_stats();
        }

        // 1. Settle 1s markout probes
        let bbos_ref = self.bbos.clone();
        let settled_markouts = self.markout.settle_due(now, |venue, sym| {
            bbos_ref
                .read()
                .get(&(venue, sym.to_string()))
                .filter(|b| b.is_valid())
                .map(|b| b.mid())
        });
        for m in settled_markouts {
            for tr in self.tasks.values_mut() {
                if let Some(ref mut ac) = tr.active_cycle {
                    if ac.cycle.cycle_id == m.cycle_id {
                        ac.cycle.markout_1s_bps = Some(m.markout_bps);
                    }
                }
                if tr.stored.config.mode == VolMode::SingleVenueMm
                    && tr.stored.config.primary_venue == m.venue
                {
                    if let Some(mm) = tr.mm_syms.get_mut(&m.symbol) {
                        mm.signal.record_markout(m.markout_bps);
                    }
                }
            }
        }

        // 2. Drive each task's state machine
        let task_ids: Vec<String> = self.tasks.keys().cloned().collect();
        for tid in task_ids {
            self.tick_task(&tid, now).await;
        }
        self.publish_snapshot();
    }

    async fn tick_task(&mut self, task_id: &str, now: i64) {
        let (is_mm, phase) = match self.tasks.get(task_id) {
            Some(tr) => (
                tr.stored.config.mode == VolMode::SingleVenueMm,
                match &tr.active_cycle {
                    Some(ac) => ac.cycle.phase,
                    None => CyclePhase::Idle,
                },
            ),
            None => return,
        };
        if is_mm {
            self.tick_mm_task(task_id, now).await;
            return;
        }

        match phase {
            CyclePhase::Idle => self.tick_idle(task_id, now).await,
            CyclePhase::QuotingEntry => self.tick_quoting_entry(task_id, now).await,
            CyclePhase::ChasingHedge => self.drive_hedge_step(task_id, false).await,
            CyclePhase::Holding => self.tick_holding(task_id, now).await,
            CyclePhase::QuotingExit => self.tick_quoting_exit(task_id, now).await,
            CyclePhase::ChasingExitHedge => self.drive_hedge_step(task_id, true).await,
            CyclePhase::Escaping => self.tick_escaping(task_id).await,
            CyclePhase::Settled => {}
        }
    }

    async fn tick_idle(&mut self, task_id: &str, now: i64) {
        let (cfg, status, cooldown_until, today_vol, today_pnl, wear_widen, last_dir, seq) = {
            let Some(tr) = self.tasks.get(task_id) else {
                return;
            };
            (
                tr.stored.config.clone(),
                tr.stored.status,
                tr.cooldown_until_ms,
                tr.today_target_vol_usd,
                tr.today_net_pnl_usd,
                tr.wear_widen_bps,
                tr.last_direction,
                tr.stored.cycle_seq,
            )
        };

        if status != TaskStatus::Running {
            return;
        }
        if now < cooldown_until {
            return;
        }

        // Phase 2: US Equity session gating (Mon-Fri 09:40-15:48 ET; skip 09:30-09:40 opening bell volatility!)
        if cfg.asset_class == AssetClass::UsEquity && !self.sim_mode {
            let now_utc = Utc::now();
            if UsEquitySession::is_opening_buffer_at(now_utc) {
                self.set_task_note(
                    task_id,
                    "us_equity_OPEN_BUFFER (避开美股开盘前10分钟剧烈波动 09:30-09:40 ET)".to_string(),
                );
                return;
            }
            let sess = UsEquitySession::at(now_utc);
            if sess != UsEquitySession::Regular {
                self.set_task_note(
                    task_id,
                    format!(
                        "us_equity_{} (等待美股常规时段 Mon-Fri 09:40-15:48 ET)",
                        sess.as_str()
                    ),
                );
                return;
            }
        }

        // Check global daily burn cap
        let (today_sum, _) = self.compute_summaries();
        let global_loss = (-today_sum.net_pnl_usd).max(0.0);
        if global_loss >= self.risk.max_global_daily_burn_usd {
            self.set_task_note(
                task_id,
                format!(
                    "global_burn_cap_reached (${:.2} >= ${:.2})",
                    global_loss, self.risk.max_global_daily_burn_usd
                ),
            );
            return;
        }

        // Check task Volume Pacer & task daily burn cap
        let secs_today = Utc::now().num_seconds_from_midnight() as u64;
        let (pacer_ok, pacer_reason) = pacer_allows_new_cycle(&cfg, today_vol, today_pnl, secs_today);
        if !pacer_ok {
            self.set_task_note(task_id, pacer_reason);
            return;
        }

        // Check both venues are healthy & have sufficient free margin ratio
        for vid in [cfg.primary_venue, cfg.hedge_venue] {
            let Some(v) = self.venues.get(&vid) else {
                self.set_task_note(task_id, format!("venue_{vid}_missing"));
                return;
            };
            if !v.is_stream_healthy() {
                self.set_task_note(task_id, format!("venue_{vid}_stream_down"));
                return;
            }
            if !self.risk.dry_run && !v.has_credentials() {
                self.set_task_note(task_id, format!("venue_{vid}_no_creds"));
                return;
            }
            if let Some(acc) = self.accounts.get(&vid) {
                if acc.equity_usd > 10.0 && acc.free_margin_ratio() < self.risk.min_free_margin_open_ratio {
                    self.set_task_note(
                        task_id,
                        format!(
                            "low_free_margin_{vid}({:.1}%)",
                            acc.free_margin_ratio() * 100.0
                        ),
                    );
                    return;
                }
            }
        }

        // Score candidate symbols and pick the best conflict-free eligible symbol
        let mut best: Option<SymbolScore> = None;
        let mut carry_gated_count = 0usize;
        let mut fee_gated_note: Option<String> = None;
        let mut edge_gated_count = 0usize;
        for sym in cfg.canonical_symbols() {
            if cfg.require_zero_fee_hedge {
                let h_taker = self
                    .specs
                    .read()
                    .get(&(cfg.hedge_venue, sym.clone()))
                    .map(|s| s.taker_fee_bps);
                if let Some(tf) = h_taker {
                    if tf > 0.05 {
                        fee_gated_note.get_or_insert_with(|| {
                            format!(
                                "hedge_fee_not_zero_{}({}: taker={:.2}bp > 0.05bp)",
                                cfg.hedge_venue, sym, tf
                            )
                        });
                        continue;
                    }
                }
            }
            let conflict =
                self.candidate_conflict(task_id, cfg.primary_venue, cfg.hedge_venue, &sym);
            let pb = self.bbos.read().get(&(cfg.primary_venue, sym.clone())).copied();
            let hb = self.bbos.read().get(&(cfg.hedge_venue, sym.clone())).copied();
            let vol = self.toxic.short_vol_bps(&sym);
            let mk = self.markout.ewma_bps(cfg.primary_venue, &sym, now);
            let stale_pen = self
                .stale_quotes
                .penalty_points(cfg.primary_venue, &sym, now);
            let eq_basis_bps =
                self.effective_pair_basis_bps(cfg.primary_venue, cfg.hedge_venue, &sym, now);
            let mut sc = score_symbol(
                &sym,
                cfg.primary_venue,
                cfg.hedge_venue,
                pb.as_ref(),
                hb.as_ref(),
                eq_basis_bps,
                vol,
                mk,
                stale_pen,
                conflict,
            );
            if sc.eligible {
                if cfg.min_funding_carry_apr_pct > 0.0 {
                    let carry_apr_pct = sc.best_funding_carry_bps_hr * 8760.0 / 100.0;
                    if carry_apr_pct < cfg.min_funding_carry_apr_pct {
                        carry_gated_count += 1;
                        continue;
                    }
                }
                // Route C: prioritize symbols with live positive executable Maker+IOC edge
                if cfg.direction_policy == DirectionPolicy::BestEdge
                    || cfg.max_entry_adverse_basis_bps < 0.0
                {
                    if let (Some(p), Some(h)) = (pb.as_ref(), hb.as_ref()) {
                        let (_, best_edge, _, _) = best_executable_edge(p, h, eq_basis_bps);
                        let min_req = if cfg.max_entry_adverse_basis_bps < 0.0 {
                            -cfg.max_entry_adverse_basis_bps - 2.5
                        } else {
                            -cfg.max_entry_adverse_basis_bps - 15.0
                        };
                        if best_edge < min_req {
                            edge_gated_count += 1;
                            continue;
                        }
                        sc.score += 4.0 * best_edge.clamp(-5.0, 10.0);
                    }
                }
                if best.as_ref().map(|b| sc.score > b.score).unwrap_or(true) {
                    best = Some(sc);
                }
            }
        }

        let Some(chosen) = best else {
            let note = if let Some(fn_note) = fee_gated_note {
                fn_note
            } else if carry_gated_count > 0 {
                format!(
                    "carry_below_min ({} symbols < {:.1}% APR)",
                    carry_gated_count, cfg.min_funding_carry_apr_pct
                )
            } else if edge_gated_count > 0 {
                format!(
                    "waiting_positive_edge ({} syms below min edge {:.2}bp)",
                    edge_gated_count, -cfg.max_entry_adverse_basis_bps
                )
            } else {
                "no_eligible_symbol (all conflicted with arb/grid or missing/wide BBO)".into()
            };
            self.set_task_note(task_id, note);
            return;
        };

        let (p_spec, h_spec) = {
            let (ps, hs) = {
                let specs = self.specs.read();
                (
                    specs.get(&(cfg.primary_venue, chosen.symbol.clone())).cloned(),
                    specs.get(&(cfg.hedge_venue, chosen.symbol.clone())).cloned(),
                )
            };
            match (ps, hs) {
                (Some(p), Some(h)) => (p, h),
                _ => {
                    self.set_task_note(task_id, format!("missing_spec_{}", chosen.symbol));
                    return;
                }
            }
        };
        let (p_bbo, h_bbo) = {
            let bbos = self.bbos.read();
            let pb = bbos.get(&(cfg.primary_venue, chosen.symbol.clone())).copied();
            let hb = bbos.get(&(cfg.hedge_venue, chosen.symbol.clone())).copied();
            match (pb, hb) {
                (Some(p), Some(h)) => (p, h),
                _ => return,
            }
        };

        let p_free = self
            .accounts
            .get(&cfg.primary_venue)
            .map(|a| a.free_margin_ratio())
            .unwrap_or(0.8);
        let h_free = self
            .accounts
            .get(&cfg.hedge_venue)
            .map(|a| a.free_margin_ratio())
            .unwrap_or(0.8);

        let eq_basis_bps =
            self.effective_pair_basis_bps(cfg.primary_venue, cfg.hedge_venue, &chosen.symbol, now);
        let side = choose_direction_with_basis(
            cfg.direction_policy,
            last_dir,
            &p_bbo,
            &h_bbo,
            p_free,
            h_free,
            seq,
            eq_basis_bps,
        );
        if self.toxic.is_side_toxic(&chosen.symbol, side, now) {
            self.set_task_note(task_id, format!("toxic_wait_{}", chosen.symbol));
            return;
        }

        let q_dec = compute_entry_quote(
            &p_spec,
            &p_bbo,
            &h_bbo,
            side,
            cfg.entry_offset_bps,
            cfg.max_entry_adverse_basis_bps,
            wear_widen,
            eq_basis_bps,
        );
        if !q_dec.allowed {
            self.set_task_note(task_id, format!("basis_gate_{}: {}", chosen.symbol, q_dec.reason));
            return;
        }

        let jittered_ntl = self
            .rng
            .jitter_f64(cfg.notional_per_cycle_usd, cfg.size_jitter_pct);
        let raw_qty = jittered_ntl / q_dec.price;
        let Some(qty) = quantize_common_qty(&p_spec, &h_spec, raw_qty, q_dec.price) else {
            self.set_task_note(task_id, format!("qty_below_min_{}", chosen.symbol));
            return;
        };
        let hold_secs = self.rng.range_u64(cfg.hold_min_secs, cfg.hold_max_secs);

        if self.risk.dry_run {
            self.set_task_note(
                task_id,
                format!(
                    "DRY_RUN ready: {} {:?} {:.5} @ {:.4} ({}, hold={}s, score={:.1})",
                    chosen.symbol, side, qty, q_dec.price, q_dec.reason, hold_secs, chosen.score
                ),
            );
            return;
        }

        // Place live/sim PostOnly entry order on Primary venue
        let cycle_id = format!("vcyc_{}_{}", cfg.id, seq + 1);
        let cloid = make_vol_cloid(&cfg.id, now, "in");
        let entry_owner = OrderOwnership {
            task_id: task_id.to_string(),
            cycle_id: cycle_id.clone(),
            symbol: chosen.symbol.clone(),
            side,
            is_hedge: false,
            is_exit: false,
        };
        self.register_owned_order(cfg.primary_venue, None, &[cloid.as_str()], entry_owner.clone());

        let primary_v = self.venues.get(&cfg.primary_venue).unwrap().clone();
        let outcome = primary_v
            .place_limit(PlaceLimitReq {
                symbol: chosen.symbol.clone(),
                side,
                price: q_dec.price,
                qty,
                policy: OrderPolicy::PostOnly,
                reduce_only: false,
                client_order_id: cloid.clone(),
            })
            .await;

        if !outcome.accepted {
            self.owned_orders_by_cloid
                .remove(&(cfg.primary_venue, cloid));
            if !outcome.post_only_rejected {
                if let Some(tr) = self.tasks.get_mut(task_id) {
                    let backoff_ms = if outcome.rate_limited { 10_000 } else { 5_000 };
                    tr.cooldown_until_ms = tr.cooldown_until_ms.max(now + backoff_ms);
                }
            }
            self.set_task_note(
                task_id,
                format!(
                    "entry_rejected({}): {:?}",
                    chosen.symbol, outcome.error
                ),
            );
            return;
        }

        let oid = outcome.order_id.unwrap_or_else(|| cloid.clone());
        let norm_cloid = outcome.client_order_id.clone();
        self.register_owned_order(
            cfg.primary_venue,
            Some(&oid),
            &[cloid.as_str(), norm_cloid.as_str()],
            entry_owner,
        );

        let cyc = CycleRecord::new(
            cycle_id.clone(),
            &cfg,
            chosen.symbol.clone(),
            side,
            qty,
            hold_secs,
            now,
        );
        let _ = self.store.upsert_cycle(&cyc);

        let entry_leader_mid = self
            .bbos
            .read()
            .get(&(VenueId::BinanceF, chosen.symbol.clone()))
            .filter(|b| b.is_valid())
            .map(|b| b.mid());

        if let Some(tr) = self.tasks.get_mut(task_id) {
            tr.stored.cycle_seq += 1;
            tr.stored.updated_ts_ms = now;
            let _ = self.store.upsert_task(&tr.stored);
            tr.last_direction = Some(side);
            tr.last_note = Some(format!(
                "quoting_entry {} {:?} {:.5} @ {:.4}",
                chosen.symbol, side, qty, q_dec.price
            ));
            let mut ac = ActiveCycleState::new(
                cyc,
                Some(TrackedOrder {
                    venue: cfg.primary_venue,
                    symbol: chosen.symbol.clone(),
                    order_id: oid.clone(),
                    client_order_id: norm_cloid.clone(),
                    side,
                    price: q_dec.price,
                    qty,
                    reduce_only: false,
                    is_hedge: false,
                    is_exit: false,
                    is_chase_maker: false,
                    placed_ts_ms: now,
                    recorded_filled_qty: 0.0,
                }),
                now,
            );
            ac.entry_leader_mid = entry_leader_mid;
            tr.active_cycle = Some(ac);
        }
        self.replay_buffered_fills(cfg.primary_venue, &oid, &[cloid.as_str(), norm_cloid.as_str()])
            .await;
    }

    async fn tick_quoting_entry(&mut self, task_id: &str, now: i64) {
        // 1. If an entry cancel is pending confirmation, wait for WS OrderClosed+grace or REST openOrders check
        //    so we NEVER prematurely drop active_cycle while a fill is still in flight!
        let pending_cancel = {
            let Some(tr) = self.tasks.get(task_id) else {
                return;
            };
            let Some(ref ac) = tr.active_cycle else {
                return;
            };
            ac.entry_cancel_requested_ms.map(|req_ms| {
                (
                    req_ms,
                    ac.entry_order_closed_ms,
                    ac.entry_cancel_retries,
                    ac.entry_cancel_reason
                        .clone()
                        .unwrap_or_else(|| "entry_cancelled".into()),
                    ac.active_order.clone(),
                    ac.cycle.primary_entry_qty,
                )
            })
        };

        if let Some((req_ms, closed_ms, retries, reason, active_ord, filled_qty)) = pending_cancel {
            if filled_qty > 1e-12 {
                // Fill beat cancel; handle_fill already transitioned phase
                if let Some(tr) = self.tasks.get_mut(task_id) {
                    if let Some(ref mut ac) = tr.active_cycle {
                        ac.entry_cancel_requested_ms = None;
                    }
                }
                return;
            }
            let confirmed_closed = self.sim_mode
                || closed_ms
                    .map(|c| now - c >= ENTRY_CANCEL_CONFIRM_GRACE_MS)
                    .unwrap_or(false);
            if confirmed_closed {
                self.finalize_unfilled_entry_cancel(task_id, now, &reason);
                return;
            }
            if now - req_ms >= ENTRY_CANCEL_POLL_MS {
                let mut still_open = false;
                if let Some(ref ord) = active_ord {
                    if let Some(v) = self.venues.get(&ord.venue).cloned() {
                        if let Ok(open_list) = v.fetch_open_orders(Some(&ord.symbol)).await {
                            still_open = open_list.iter().any(|o| {
                                o.order_id == ord.order_id
                                    || o.client_order_id
                                        .as_deref()
                                        .map(|c| c == ord.client_order_id)
                                        .unwrap_or(false)
                            });
                        }
                    }
                }
                if still_open && retries < 3 {
                    if let Some(ref ord) = active_ord {
                        warn!(
                            "[vol-engine] [{}] entry order {} still open after cancel -> retrying ({}/3)",
                            task_id,
                            ord.order_id,
                            retries + 1
                        );
                        self.cancel_tracked_order(ord).await;
                    }
                    if let Some(tr) = self.tasks.get_mut(task_id) {
                        if let Some(ref mut ac) = tr.active_cycle {
                            ac.entry_cancel_retries += 1;
                            ac.entry_cancel_requested_ms = Some(now);
                        }
                    }
                } else {
                    self.finalize_unfilled_entry_cancel(task_id, now, &reason);
                }
            }
            return;
        }

        // 2. Normal QuotingEntry checks: stale age or BBO drift
        let check = {
            let Some(tr) = self.tasks.get(task_id) else {
                return;
            };
            let Some(ref ac) = tr.active_cycle else {
                return;
            };
            let Some(ref ord) = ac.active_order else {
                // Order closed without fill (e.g. venue cancelled/expired)
                if ac.cycle.primary_entry_qty <= 1e-12
                    && ac
                        .entry_order_closed_ms
                        .map(|c| now - c >= ENTRY_CANCEL_CONFIRM_GRACE_MS)
                        .unwrap_or(false)
                {
                    self.finalize_unfilled_entry_cancel(task_id, now, "entry_order_closed");
                }
                return;
            };
            let cfg = &tr.stored.config;
            let age_secs = ((now - ord.placed_ts_ms).max(0) / 1000) as u64;
            let req_ms = cfg.entry_requote_ms.clamp(400, 10_000) as i64;
            let drift_thresh_bps = if cfg.entry_fair_pull_bps > 0.0 { 1.0 } else { 2.0 };
            if age_secs >= cfg.max_order_age_secs {
                Some(("stale_age", ord.clone()))
            } else if now - ac.last_requote_ts_ms >= req_ms {
                // Check if BBO drifted away
                let pb = self.bbos.read().get(&(ord.venue, ord.symbol.clone())).copied();
                if let Some(bbo) = pb.filter(|b| b.is_valid()) {
                    let ref_px = match ord.side {
                        Side::Buy => bbo.bid,
                        Side::Sell => bbo.ask,
                    };
                    let drift_bps = ((ref_px / ord.price) - 1.0).abs() * 10_000.0;
                    if drift_bps >= drift_thresh_bps {
                        Some(("bbo_drift", ord.clone()))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        };

        if let Some((reason, ord)) = check {
            let close_reason = format!("entry_requote_{reason}");
            if let Some(tr) = self.tasks.get_mut(task_id) {
                if let Some(ref mut ac) = tr.active_cycle {
                    if ac.cycle.primary_entry_qty <= 1e-12 {
                        ac.entry_cancel_requested_ms = Some(now);
                        ac.entry_cancel_reason = Some(close_reason.clone());
                    }
                }
            }
            self.cancel_tracked_order(&ord).await;
            if self.sim_mode {
                self.finalize_unfilled_entry_cancel(task_id, now, &close_reason);
            }
        }
    }

    fn finalize_unfilled_entry_cancel(&mut self, task_id: &str, now: i64, reason: &str) {
        let mut stale_sym: Option<(VenueId, String)> = None;
        if let Some(tr) = self.tasks.get_mut(task_id) {
            if let Some(ref mut ac) = tr.active_cycle {
                if ac.cycle.primary_entry_qty <= 1e-12 {
                    if reason == "entry_requote_stale_age" {
                        stale_sym = Some((ac.cycle.primary_venue, ac.cycle.symbol.clone()));
                    }
                    ac.active_order = None;
                    ac.cycle.phase = CyclePhase::Settled;
                    ac.cycle.settled_ts_ms = Some(now);
                    ac.cycle.close_reason = Some(reason.to_string());
                    let _ = self.store.upsert_cycle(&ac.cycle);
                    tr.active_cycle = None;
                    if tr.stored.status == TaskStatus::Stopping {
                        tr.stored.status = TaskStatus::Stopped;
                        let _ = self.store.upsert_task(&tr.stored);
                    }
                }
            }
        }
        if let Some((pv, sym)) = stale_sym {
            let n = self.stale_quotes.record_stale(pv, &sym, now);
            info!(
                "[vol-engine] [{}] stale_age demotion {} on {} (streak={}, penalty={:.1}pts)",
                task_id,
                sym,
                pv,
                n,
                self.stale_quotes.penalty_points(pv, &sym, now)
            );
        }
    }

    /// Compute remaining hedge quantity for entry or exit.
    /// When `is_exit` and the primary leg is already flat (`p_open < primary_dust`),
    /// always close the ENTIRE remaining open hedge leg (`h_open`) — even if an earlier
    /// over-hedge made `hedge_entry_qty > primary_entry_qty`!
    fn remaining_hedge_qty(cycle: &CycleRecord, is_exit: bool, primary_dust: f64) -> f64 {
        if is_exit {
            let p_open = (cycle.primary_entry_qty - cycle.primary_exit_qty).max(0.0);
            let h_open = (cycle.hedge_entry_qty - cycle.hedge_exit_qty).max(0.0);
            if p_open < primary_dust {
                h_open
            } else {
                (cycle.primary_exit_qty - cycle.hedge_exit_qty)
                    .max(0.0)
                    .min(h_open)
            }
        } else {
            (cycle.primary_entry_qty - cycle.hedge_entry_qty).max(0.0)
        }
    }

    async fn drive_hedge_step(&mut self, task_id: &str, is_exit: bool) {
        let now = now_ms();
        let plan = {
            let Some(tr) = self.tasks.get_mut(task_id) else {
                return;
            };
            let Some(ref mut ac) = tr.active_cycle else {
                return;
            };
            if now < ac.next_hedge_retry_ms {
                return;
            }
            let cfg = tr.stored.config.clone();
            let p_dust = Self::qty_step_for(&self.specs, cfg.primary_venue, &ac.cycle.symbol);
            let dust = Self::qty_step_for(&self.specs, cfg.hedge_venue, &ac.cycle.symbol);
            let rem_qty = Self::remaining_hedge_qty(&ac.cycle, is_exit, p_dust);
            if rem_qty < dust {
                let p_open = (ac.cycle.primary_entry_qty - ac.cycle.primary_exit_qty).max(0.0);
                let h_open = (ac.cycle.hedge_entry_qty - ac.cycle.hedge_exit_qty).max(0.0);
                if is_exit && p_open < p_dust && h_open < dust {
                    ac.active_order = None;
                    ac.cycle.phase = CyclePhase::Settled;
                    ac.cycle.settled_ts_ms = Some(now);
                    if ac.cycle.close_reason.is_none() {
                        ac.cycle.close_reason = Some("completed".into());
                    }
                    ac.cycle.recompute_attribution(None);
                    let settled = ac.cycle.clone();
                    let _ = self.store.upsert_cycle(&settled);
                    let cd_secs = self
                        .rng
                        .range_u64(tr.stored.config.cooldown_min_secs, tr.stored.config.cooldown_max_secs);
                    tr.cooldown_until_ms = now + (cd_secs as i64) * 1000;
                    tr.active_cycle = None;
                    if tr.stored.status == TaskStatus::Stopping {
                        tr.stored.status = TaskStatus::Stopped;
                        let _ = self.store.upsert_task(&tr.stored);
                    }
                    info!(
                        "[vol-engine] [{}] cycle {} SETTLED (drive_hedge_step caught flat): vol=${:.1} net=${:+.4}",
                        task_id, settled.cycle_id, settled.target_volume_usd, settled.net_pnl_usd
                    );
                    let _ = self.store.compute_and_write_venue_ledger();
                } else if is_exit && p_open >= p_dust {
                    // All exited primary qty is hedged (`rem_qty < dust`), resume QuotingExit for remaining primary qty!
                    ac.active_order = None;
                    ac.cycle.phase = CyclePhase::QuotingExit;
                    let _ = self.store.upsert_cycle(&ac.cycle);
                } else if !is_exit && ac.cycle.primary_entry_qty >= p_dust && h_open >= dust {
                    ac.active_order = None;
                    ac.cycle.phase = CyclePhase::Holding;
                    ac.cycle.entered_ts_ms = Some(now);
                    let _ = self.store.upsert_cycle(&ac.cycle);
                }
                return;
            }
            let hedge_side = if is_exit {
                ac.cycle.primary_side
            } else {
                ac.cycle.primary_side.opposite()
            };
            let chase_start = *ac.chase_started_ts_ms.get_or_insert(now);
            let elapsed_ms = (now - chase_start).max(0) as u64;

            let use_ioc = cfg.mode == VolMode::CrossMakerTaker
                || elapsed_ms >= cfg.chase_timeout_ms;

            if use_ioc {
                let prev_ord = ac.active_order.take();
                Some((
                    true,
                    prev_ord,
                    cfg,
                    ac.cycle.cycle_id.clone(),
                    ac.cycle.symbol.clone(),
                    hedge_side,
                    rem_qty,
                ))
            } else {
                // M2 Chase PostOnly: place if none active, or re-peg if BBO moved >= 1 tick and >= 500ms elapsed
                let need_replace = match &ac.active_order {
                    None => true,
                    Some(ord) => {
                        if now - ac.last_requote_ts_ms < 500 {
                            false
                        } else {
                            let spec = self
                                .specs
                                .read()
                                .get(&(cfg.hedge_venue, ac.cycle.symbol.clone()))
                                .cloned();
                            let bbo = self
                                .bbos
                                .read()
                                .get(&(cfg.hedge_venue, ac.cycle.symbol.clone()))
                                .copied();
                            if let (Some(spec), Some(bbo)) = (spec, bbo) {
                                let target = compute_chase_maker_price(&spec, &bbo, hedge_side);
                                (target - ord.price).abs() >= spec.tick_size * 0.9
                            } else {
                                false
                            }
                        }
                    }
                };
                if need_replace {
                    let prev_ord = ac.active_order.take();
                    ac.last_requote_ts_ms = now;
                    Some((
                        false,
                        prev_ord,
                        cfg,
                        ac.cycle.cycle_id.clone(),
                        ac.cycle.symbol.clone(),
                        hedge_side,
                        rem_qty,
                    ))
                } else {
                    None
                }
            }
        };

        let Some((use_ioc, prev_ord, cfg, cycle_id, symbol, hedge_side, rem_qty)) = plan else {
            return;
        };
        if let Some(o) = prev_ord {
            self.cancel_tracked_order(&o).await;
            // In live mode, pause CHASE_CANCEL_GRACE_MS after cancelling a resting chase order
            // so any in-flight WS fill on the cancelled order lands before placing a replacement
            // or firing IOC — eliminating cancel-vs-fill double-hedges.
            if !self.sim_mode {
                if let Some(tr) = self.tasks.get_mut(task_id) {
                    if let Some(ref mut ac) = tr.active_cycle {
                        ac.next_hedge_retry_ms =
                            ac.next_hedge_retry_ms.max(now_ms() + CHASE_CANCEL_GRACE_MS);
                    }
                }
                return;
            }
        }
        if use_ioc {
            if cfg.mode != VolMode::CrossMakerTaker {
                if let Some(tr) = self.tasks.get_mut(task_id) {
                    if let Some(ref mut ac) = tr.active_cycle {
                        ac.cycle.chase_escape_count += 1;
                    }
                }
            }
            self.fire_hedge_ioc(task_id, rem_qty, hedge_side, is_exit).await;
        } else {
            self.place_chase_maker(task_id, &cfg, &cycle_id, &symbol, hedge_side, rem_qty, is_exit)
                .await;
        }
    }

    fn record_hedge_error(&mut self, task_id: &str, err_detail: &str) {
        let now = now_ms();
        if let Some(tr) = self.tasks.get_mut(task_id) {
            if let Some(ref mut ac) = tr.active_cycle {
                ac.consecutive_hedge_errors += 1;
                let count = ac.consecutive_hedge_errors;
                let backoff_ms = if self.sim_mode {
                    0
                } else {
                    (1_000u64 << count.min(4)).min(15_000) as i64
                };
                ac.next_hedge_retry_ms = now + backoff_ms;
                tr.last_note = Some(format!("hedge_error({count}): {err_detail}"));
                if count >= MAX_CONSECUTIVE_HEDGE_ERRORS {
                    let msg = format!(
                        "Hedge venue {} failed {}x consecutively ({}) -> escaping flat & halting task",
                        tr.stored.config.hedge_venue, count, err_detail
                    );
                    error!("[vol-engine] [{}] {}", task_id, msg);
                    self.store.log_event("ERROR", Some(task_id), &msg);
                    ac.flatten_requested = true;
                    ac.cycle.phase = CyclePhase::Escaping;
                    ac.cycle.close_reason = Some("hedge_consecutive_errors_escape".into());
                    ac.active_order = None;
                    let _ = self.store.upsert_cycle(&ac.cycle);
                    let _ = self.store.compute_and_write_venue_ledger();
                    tr.stored.status = TaskStatus::HaltedRisk;
                    tr.stored.status_reason = Some(msg.clone());
                    tr.stored.updated_ts_ms = now;
                    let _ = self.store.upsert_task(&tr.stored);
                    let alert = format!("🚨 [刷量连续对冲失败停机] 任务 {} 已触发 HALTED_RISK\n{}", task_id, msg);
                    self.notify_telegram("vol.halt_hedge_errors", alert);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn place_chase_maker(
        &mut self,
        task_id: &str,
        cfg: &VolTaskConfig,
        cycle_id: &str,
        symbol: &str,
        side: Side,
        qty: f64,
        is_exit: bool,
    ) {
        let Some(h_spec) = self
            .specs
            .read()
            .get(&(cfg.hedge_venue, symbol.to_string()))
            .cloned()
        else {
            return;
        };
        let Some(h_bbo) = self
            .bbos
            .read()
            .get(&(cfg.hedge_venue, symbol.to_string()))
            .copied()
        else {
            return;
        };
        let px = compute_chase_maker_price(&h_spec, &h_bbo, side);
        let now = now_ms();
        let cloid = make_vol_cloid(&cfg.id, now, if is_exit { "chx" } else { "che" });
        let owner = OrderOwnership {
            task_id: task_id.to_string(),
            cycle_id: cycle_id.to_string(),
            symbol: symbol.to_string(),
            side,
            is_hedge: true,
            is_exit,
        };
        self.register_owned_order(cfg.hedge_venue, None, &[cloid.as_str()], owner.clone());
        let venue = self.venues.get(&cfg.hedge_venue).unwrap().clone();
        let outcome = venue
            .place_limit(PlaceLimitReq {
                symbol: symbol.to_string(),
                side,
                price: px,
                qty,
                policy: OrderPolicy::PostOnly,
                reduce_only: is_exit,
                client_order_id: cloid.clone(),
            })
            .await;

        if !outcome.accepted {
            self.owned_orders_by_cloid
                .remove(&(cfg.hedge_venue, cloid));
            if outcome.post_only_rejected {
                // Spread collapsed to 1 tick -> retry next fast tick or IOC if timeout reached
                return;
            }
            let err_str = outcome
                .error
                .clone()
                .unwrap_or_else(|| "unknown_chase_error".into());
            warn!("[vol-engine] [{}] chase PostOnly failed: {}", task_id, err_str);
            self.record_hedge_error(task_id, &err_str);
            return;
        }

        let oid = outcome.order_id.unwrap_or_else(|| cloid.clone());
        let norm_cloid = outcome.client_order_id.clone();
        self.register_owned_order(
            cfg.hedge_venue,
            Some(&oid),
            &[cloid.as_str(), norm_cloid.as_str()],
            owner,
        );
        if let Some(tr) = self.tasks.get_mut(task_id) {
            if let Some(ref mut ac) = tr.active_cycle {
                ac.consecutive_hedge_errors = 0;
                ac.next_hedge_retry_ms = 0;
                ac.active_order = Some(TrackedOrder {
                    venue: cfg.hedge_venue,
                    symbol: symbol.to_string(),
                    order_id: oid.clone(),
                    client_order_id: norm_cloid.clone(),
                    side,
                    price: px,
                    qty,
                    reduce_only: is_exit,
                    is_hedge: true,
                    is_exit,
                    is_chase_maker: true,
                    placed_ts_ms: now,
                    recorded_filled_qty: 0.0,
                });
            }
        }
        self.replay_buffered_fills(cfg.hedge_venue, &oid, &[cloid.as_str(), norm_cloid.as_str()])
            .await;
    }

    async fn fire_hedge_ioc(
        &mut self,
        task_id: &str,
        qty: f64,
        side: Side,
        is_exit: bool,
    ) {
        let (cfg, cycle_id, symbol) = {
            let Some(tr) = self.tasks.get(task_id) else {
                return;
            };
            let Some(ref ac) = tr.active_cycle else {
                return;
            };
            (
                tr.stored.config.clone(),
                ac.cycle.cycle_id.clone(),
                ac.cycle.symbol.clone(),
            )
        };
        let Some(h_spec) = self
            .specs
            .read()
            .get(&(cfg.hedge_venue, symbol.clone()))
            .cloned()
        else {
            return;
        };
        let Some(h_bbo) = self
            .bbos
            .read()
            .get(&(cfg.hedge_venue, symbol.clone()))
            .copied()
        else {
            return;
        };
        let px = compute_ioc_price(&h_spec, &h_bbo, side, cfg.ioc_slippage_bps);
        let now = now_ms();
        let cloid = make_vol_cloid(&cfg.id, now, "ioc");
        let owner = OrderOwnership {
            task_id: task_id.to_string(),
            cycle_id,
            symbol: symbol.clone(),
            side,
            is_hedge: true,
            is_exit,
        };
        self.register_owned_order(cfg.hedge_venue, None, &[cloid.as_str()], owner.clone());
        let venue = self.venues.get(&cfg.hedge_venue).unwrap().clone();
        let outcome = venue
            .place_limit(PlaceLimitReq {
                symbol: symbol.clone(),
                side,
                price: px,
                qty,
                policy: OrderPolicy::Ioc,
                reduce_only: is_exit,
                client_order_id: cloid.clone(),
            })
            .await;

        if outcome.accepted {
            let oid = outcome.order_id.unwrap_or_else(|| cloid.clone());
            let norm_cloid = outcome.client_order_id.clone();
            self.register_owned_order(
                cfg.hedge_venue,
                Some(&oid),
                &[cloid.as_str(), norm_cloid.as_str()],
                owner,
            );
            if let Some(tr) = self.tasks.get_mut(task_id) {
                if let Some(ref mut ac) = tr.active_cycle {
                    ac.consecutive_hedge_errors = 0;
                    // In live mode, wait HEDGE_IOC_INFLIGHT_GRACE_MS for the WS fill event
                    // before allowing another hedge retry (prevents duplicate IOC double-hedges
                    // on async-sequencer venues like Lighter/Lighter-RH).
                    ac.next_hedge_retry_ms = if self.sim_mode {
                        0
                    } else {
                        now_ms() + HEDGE_IOC_INFLIGHT_GRACE_MS
                    };
                }
            }
            self.replay_buffered_fills(
                cfg.hedge_venue,
                &oid,
                &[cloid.as_str(), norm_cloid.as_str()],
            )
            .await;
        } else {
            self.owned_orders_by_cloid
                .remove(&(cfg.hedge_venue, cloid));
            let err_str = outcome
                .error
                .clone()
                .unwrap_or_else(|| "unknown_ioc_error".into());
            // If an EXIT reduce-only IOC is rejected with REDUCE_ONLY_WOULD_INCREASE (or equivalent),
            // verify the live exchange position: if already flat on the venue (e.g. venue rounded dust
            // to zero), reconcile remaining dust cleanly and settle instead of looping/halting!
            let err_upper = err_str.to_ascii_uppercase();
            if is_exit
                && (err_upper.contains("REDUCE_ONLY")
                    || err_upper.contains("REDUCE ONLY")
                    || err_upper.contains("POSITION IS ZERO"))
            {
                if let Ok(snap) = venue.fetch_account_snapshot().await {
                    let h_dust = Self::qty_step_for(&self.specs, cfg.hedge_venue, &symbol);
                    let live_qty = snap
                        .positions
                        .iter()
                        .find(|p| p.symbol == symbol)
                        .map(|p| p.qty)
                        .unwrap_or(0.0);
                    // Side being placed is `side` (closing the opposite-signed open hedge position)
                    let open_same_dir = live_qty * side.opposite().sign();
                    if open_same_dir < h_dust {
                        info!(
                            "[vol-engine] [{}] hedge venue {} confirmed flat for {} (live_qty={:.6}) after reduce-only reject -> reconciling dust {:.6}",
                            task_id, cfg.hedge_venue, symbol, live_qty, qty
                        );
                        if let Some(tr) = self.tasks.get_mut(task_id) {
                            if let Some(ref mut ac) = tr.active_cycle {
                                ac.consecutive_hedge_errors = 0;
                                ac.next_hedge_retry_ms = 0;
                                ac.consecutive_escape_errors = 0;
                                ac.next_escape_retry_ms = 0;
                                let missing_h = (ac.cycle.hedge_entry_qty - ac.cycle.hedge_exit_qty).max(0.0);
                                if missing_h > 0.0 {
                                    let est_px = self
                                        .bbos
                                        .read()
                                        .get(&(cfg.hedge_venue, ac.cycle.symbol.clone()))
                                        .filter(|b| b.is_valid())
                                        .map(|b| b.mid())
                                        .or_else(|| {
                                            (ac.cycle.primary_exit_qty > 1e-12)
                                                .then(|| ac.cycle.primary_exit_notional / ac.cycle.primary_exit_qty)
                                        })
                                        .or_else(|| {
                                            (ac.cycle.hedge_entry_qty > 1e-12)
                                                .then(|| ac.cycle.hedge_entry_notional / ac.cycle.hedge_entry_qty)
                                        })
                                        .unwrap_or(0.0);
                                    ac.cycle.hedge_exit_qty = ac.cycle.hedge_entry_qty;
                                    ac.cycle.hedge_exit_notional += missing_h * est_px;
                                }
                                let p_open =
                                    (ac.cycle.primary_entry_qty - ac.cycle.primary_exit_qty).max(0.0);
                                let p_dust = Self::qty_step_for(
                                    &self.specs,
                                    cfg.primary_venue,
                                    &ac.cycle.symbol,
                                );
                                if p_open < p_dust {
                                    ac.active_order = None;
                                    ac.cycle.phase = CyclePhase::Settled;
                                    ac.cycle.settled_ts_ms = Some(now_ms());
                                    if ac.cycle.close_reason.is_none() {
                                        ac.cycle.close_reason = Some("completed_dust_reconciled".into());
                                    }
                                    ac.cycle.recompute_attribution(None);
                                    let settled = ac.cycle.clone();
                                    let _ = self.store.upsert_cycle(&settled);
                                    let cd_secs = self.rng.range_u64(
                                        tr.stored.config.cooldown_min_secs,
                                        tr.stored.config.cooldown_max_secs,
                                    );
                                    tr.cooldown_until_ms = now_ms() + (cd_secs as i64) * 1000;
                                    tr.active_cycle = None;
                                    if tr.stored.status == TaskStatus::Stopping {
                                        tr.stored.status = TaskStatus::Stopped;
                                        let _ = self.store.upsert_task(&tr.stored);
                                    }
                                    info!(
                                        "[vol-engine] [{}] cycle {} SETTLED (dust reconciled): vol=${:.1} net=${:+.4}",
                                        task_id, settled.cycle_id, settled.target_volume_usd, settled.net_pnl_usd
                                    );
                                } else {
                                    let _ = self.store.upsert_cycle(&ac.cycle);
                                }
                            }
                        }
                        self.refresh_task_stats();
                        let _ = self.store.compute_and_write_venue_ledger();
                        return;
                    }
                }
            }
            warn!("[vol-engine] [{}] hedge IOC error: {}", task_id, err_str);
            self.record_hedge_error(task_id, &err_str);
        }
    }

    async fn tick_holding(&mut self, task_id: &str, now: i64) {
        let Some(tr) = self.tasks.get_mut(task_id) else {
            return;
        };
        let Some(ref mut ac) = tr.active_cycle else {
            return;
        };

        // Accrue estimated hourly funding carry every >= 5s
        let dt_ms = now - ac.last_funding_ts_ms;
        if dt_ms >= 5_000 {
            let dt_hours = (dt_ms as f64) / 3_600_000.0;
            let bbos = self.bbos.read();
            let p_bbo = bbos.get(&(ac.cycle.primary_venue, ac.cycle.symbol.clone()));
            let h_bbo = bbos.get(&(ac.cycle.hedge_venue, ac.cycle.symbol.clone()));
            if let (Some(pb), Some(hb)) = (p_bbo, h_bbo) {
                let p_notional = ac.cycle.primary_open_qty().abs() * pb.mid();
                let h_notional = ac.cycle.hedge_open_qty().abs() * hb.mid();
                // Positive funding means longs pay shorts -> signed cashflow = -sign * notional * rate
                let p_cash = -ac.cycle.primary_side.sign() * p_notional * pb.funding_rate_hourly * dt_hours;
                let h_cash = -ac.cycle.primary_side.opposite().sign()
                    * h_notional
                    * hb.funding_rate_hourly
                    * dt_hours;
                ac.cycle.primary_est_funding_usd += p_cash;
                ac.cycle.hedge_est_funding_usd += h_cash;
                ac.cycle.est_funding_pnl_usd =
                    ac.cycle.primary_est_funding_usd + ac.cycle.hedge_est_funding_usd;
            }
            ac.last_funding_ts_ms = now;
        }

        let entered = ac.cycle.entered_ts_ms.unwrap_or(ac.cycle.started_ts_ms);
        let held_secs = ((now - entered).max(0) / 1000) as u64;
        let eod_unwind = !self.sim_mode
            && tr.stored.config.asset_class == AssetClass::UsEquity
            && tr.stored.config.eod_flatten_equity
            && UsEquitySession::now() != UsEquitySession::Regular;

        // Smart carry hold extension: if planned hold elapsed while underwater AND live funding carry
        // in our open direction is still positive, hold up to `carry_extend_hold_max_secs` so funding
        // + basis mean-reversion amortize entry wear instead of locking in a loss.
        let mut extend_for_carry = false;
        let extend_cap = tr.stored.config.carry_extend_hold_max_secs;
        if held_secs >= ac.cycle.planned_hold_secs
            && !ac.flatten_requested
            && !eod_unwind
            && extend_cap > ac.cycle.planned_hold_secs
            && held_secs < extend_cap
        {
            let bbos = self.bbos.read();
            if let (Some(pb), Some(hb)) = (
                bbos.get(&(ac.cycle.primary_venue, ac.cycle.symbol.clone())),
                bbos.get(&(ac.cycle.hedge_venue, ac.cycle.symbol.clone())),
            ) {
                let dir_hourly = -ac.cycle.primary_side.sign() * pb.funding_rate_hourly
                    - ac.cycle.primary_side.opposite().sign() * hb.funding_rate_hourly;
                let dir_apr_pct = dir_hourly * 8760.0 * 100.0;
                let p_open = ac.cycle.primary_open_qty().abs();
                let h_open = ac.cycle.hedge_open_qty().abs();
                let p_mtm = if p_open > 1e-12 && ac.cycle.primary_entry_qty > 1e-12 {
                    let avg_in = ac.cycle.primary_entry_notional / ac.cycle.primary_entry_qty;
                    ac.cycle.primary_side.sign() * (pb.mid() - avg_in) * p_open
                } else {
                    0.0
                };
                let h_mtm = if h_open > 1e-12 && ac.cycle.hedge_entry_qty > 1e-12 {
                    let avg_in = ac.cycle.hedge_entry_notional / ac.cycle.hedge_entry_qty;
                    ac.cycle.primary_side.opposite().sign() * (hb.mid() - avg_in) * h_open
                } else {
                    0.0
                };
                let est_net_usd = p_mtm + h_mtm
                    - ac.cycle.primary_fee_usd
                    - ac.cycle.hedge_fee_usd
                    + ac.cycle.est_funding_pnl_usd;
                let min_carry = tr.stored.config.min_funding_carry_apr_pct.max(5.0);
                if dir_apr_pct >= min_carry && est_net_usd < 0.0 {
                    extend_for_carry = true;
                    tr.last_note = Some(format!(
                        "carry_hold_extend ({}s/{}s, carry=+{:.1}% APR, est_net=${:.3})",
                        held_secs, extend_cap, dir_apr_pct, est_net_usd
                    ));
                }
            }
        }

        if (held_secs >= ac.cycle.planned_hold_secs && !extend_for_carry)
            || ac.flatten_requested
            || eod_unwind
        {
            ac.cycle.phase = CyclePhase::QuotingExit;
            ac.exit_started_ts_ms = Some(now);
            if eod_unwind && ac.cycle.close_reason.is_none() {
                ac.cycle.close_reason = Some("us_equity_eod_unwind".into());
            }
            let _ = self.store.upsert_cycle(&ac.cycle);
            info!(
                "[vol-engine] [{}] cycle {} -> QUOTING_EXIT (held={}s eod={})",
                task_id, ac.cycle.cycle_id, held_secs, eod_unwind
            );
        }
    }

    async fn tick_quoting_exit(&mut self, task_id: &str, now: i64) {
        enum ExitAction {
            None,
            CancelOnly {
                prev: TrackedOrder,
                note: String,
            },
            Escalate {
                prev: Option<TrackedOrder>,
                reason: String,
            },
            Place {
                prev: Option<TrackedOrder>,
                cfg: VolTaskConfig,
                cycle_id: String,
                symbol: String,
                exit_side: Side,
                qty: f64,
                px: f64,
            },
        }

        let action = 'plan: {
            let Some(tr) = self.tasks.get_mut(task_id) else {
                return;
            };
            let Some(ref mut ac) = tr.active_cycle else {
                return;
            };
            let cfg = tr.stored.config.clone();
            let exit_side = ac.cycle.primary_side.opposite();
            let rem_qty = (ac.cycle.primary_entry_qty - ac.cycle.primary_exit_qty).max(0.0);
            let dust = Self::qty_step_for(&self.specs, cfg.primary_venue, &ac.cycle.symbol);
            if rem_qty < dust {
                ac.cycle.phase = CyclePhase::ChasingExitHedge;
                return;
            }

            let exit_start = *ac.exit_started_ts_ms.get_or_insert(now);
            let exit_elapsed_secs = ((now - exit_start).max(0) / 1000) as u64;

            let Some(p_spec) = self
                .specs
                .read()
                .get(&(cfg.primary_venue, ac.cycle.symbol.clone()))
                .cloned()
            else {
                return;
            };
            let (p_bbo, h_bbo) = {
                let bbos = self.bbos.read();
                let pb = bbos.get(&(cfg.primary_venue, ac.cycle.symbol.clone())).copied();
                let hb = bbos.get(&(cfg.hedge_venue, ac.cycle.symbol.clone())).copied();
                match (pb, hb) {
                    (Some(p), Some(h)) => (p, h),
                    _ => return,
                }
            };

            // 1. Bounded exit timeout & US equity EOD / after-hours safety (evaluated BEFORE toxic gate
            //    so sustained toxic hard-pulls can NEVER deadlock a position in QuotingExit!).
            let eq_session = if !self.sim_mode
                && cfg.asset_class == AssetClass::UsEquity
                && cfg.eod_flatten_equity
            {
                Some(UsEquitySession::now())
            } else {
                None
            };

            let escalate_reason: Option<String> = match eq_session {
                Some(UsEquitySession::PreClose)
                    if exit_elapsed_secs >= US_EQUITY_PRECLOSE_FORCE_ESCAPE_SECS =>
                {
                    Some("us_equity_eod_force_escape".into())
                }
                Some(UsEquitySession::Extended | UsEquitySession::Closed) => {
                    let tight_books = p_bbo.is_valid()
                        && h_bbo.is_valid()
                        && p_bbo.spread_bps() <= US_EQUITY_AFTERHOURS_MAX_PRIMARY_SPREAD_BPS
                        && h_bbo.spread_bps() <= US_EQUITY_AFTERHOURS_MAX_HEDGE_SPREAD_BPS;
                    if !tight_books {
                        let note = format!(
                            "us_equity_exit_waiting_liquidity (p_spd={:.1}bp h_spd={:.1}bp)",
                            p_bbo.spread_bps(),
                            h_bbo.spread_bps()
                        );
                        tr.last_note = Some(note.clone());
                        if let Some(prev) = ac.active_order.take() {
                            break 'plan ExitAction::CancelOnly { prev, note };
                        }
                        break 'plan ExitAction::None;
                    }
                    if exit_elapsed_secs >= US_EQUITY_AFTERHOURS_FORCE_ESCAPE_SECS {
                        Some("us_equity_afterhours_force_escape".into())
                    } else {
                        None
                    }
                }
                _ => {
                    if exit_elapsed_secs >= MAX_QUOTING_EXIT_SECS {
                        Some("quoting_exit_timeout".into())
                    } else {
                        None
                    }
                }
            };

            if let Some(reason) = escalate_reason {
                let prev = ac.active_order.take();
                ac.cycle.phase = CyclePhase::Escaping;
                if ac.cycle.close_reason.is_none() {
                    ac.cycle.close_reason = Some(reason.clone());
                }
                let _ = self.store.upsert_cycle(&ac.cycle);
                ExitAction::Escalate { prev, reason }
            } else if self.toxic.is_side_toxic(&ac.cycle.symbol, exit_side, now) {
                ExitAction::None
            } else {
                let elapsed_frac = match eq_session {
                    Some(UsEquitySession::Extended | UsEquitySession::Closed) => 1.5,
                    Some(UsEquitySession::PreClose) => {
                        (((now - exit_start).max(0) as f64) / 1000.0) / 120.0
                    }
                    _ => {
                        let decay_window = (ac.cycle.planned_hold_secs / 2).clamp(15, 600) as f64;
                        (((now - exit_start).max(0) as f64) / 1000.0) / decay_window
                    }
                };

                let eq_basis_bps = Self::effective_pair_basis_bps_from(
                    &self.basis_map,
                    &self.usdg_fx,
                    cfg.primary_venue,
                    cfg.hedge_venue,
                    &ac.cycle.symbol,
                    now,
                );
                let q_dec = compute_exit_quote(
                    &p_spec,
                    &p_bbo,
                    &h_bbo,
                    exit_side,
                    ac.cycle.entry_basis_bps,
                    cfg.exit_start_edge_bps,
                    cfg.exit_end_edge_bps,
                    elapsed_frac,
                    eq_basis_bps,
                );
                if !q_dec.allowed {
                    ExitAction::None
                } else {
                    let need_replace = match &ac.active_order {
                        None => true,
                        Some(ord) => {
                            now - ac.last_requote_ts_ms >= 3_000
                                && ((q_dec.price - ord.price).abs() / ord.price * 10_000.0) >= 1.5
                        }
                    };
                    if need_replace {
                        let prev = ac.active_order.take();
                        ac.last_requote_ts_ms = now;
                        ExitAction::Place {
                            prev,
                            cfg,
                            cycle_id: ac.cycle.cycle_id.clone(),
                            symbol: ac.cycle.symbol.clone(),
                            exit_side,
                            qty: rem_qty,
                            px: q_dec.price,
                        }
                    } else {
                        ExitAction::None
                    }
                }
            }
        };

        let (prev, cfg, cycle_id, symbol, exit_side, qty, px) = match action {
            ExitAction::None => return,
            ExitAction::CancelOnly { prev, note } => {
                self.cancel_tracked_order(&prev).await;
                self.set_task_note(task_id, note);
                return;
            }
            ExitAction::Escalate { prev, reason } => {
                if let Some(o) = prev {
                    self.cancel_tracked_order(&o).await;
                }
                warn!(
                    "[vol-engine] [{}] QuotingExit escalated -> ESCAPING (reason={})",
                    task_id, reason
                );
                self.set_task_note(task_id, format!("escalated_exit ({reason})"));
                return;
            }
            ExitAction::Place {
                prev,
                cfg,
                cycle_id,
                symbol,
                exit_side,
                qty,
                px,
            } => (prev, cfg, cycle_id, symbol, exit_side, qty, px),
        };
        if let Some(o) = prev {
            self.cancel_tracked_order(&o).await;
        }
        let cloid = make_vol_cloid(&cfg.id, now, "out");
        let owner = OrderOwnership {
            task_id: task_id.to_string(),
            cycle_id,
            symbol: symbol.clone(),
            side: exit_side,
            is_hedge: false,
            is_exit: true,
        };
        self.register_owned_order(cfg.primary_venue, None, &[cloid.as_str()], owner.clone());
        let venue = self.venues.get(&cfg.primary_venue).unwrap().clone();
        let outcome = venue
            .place_limit(PlaceLimitReq {
                symbol: symbol.clone(),
                side: exit_side,
                price: px,
                qty,
                policy: OrderPolicy::PostOnly,
                reduce_only: true,
                client_order_id: cloid.clone(),
            })
            .await;

        if outcome.accepted {
            let oid = outcome.order_id.unwrap_or_else(|| cloid.clone());
            let norm_cloid = outcome.client_order_id.clone();
            self.register_owned_order(
                cfg.primary_venue,
                Some(&oid),
                &[cloid.as_str(), norm_cloid.as_str()],
                owner,
            );
            if let Some(tr) = self.tasks.get_mut(task_id) {
                if let Some(ref mut ac) = tr.active_cycle {
                    ac.active_order = Some(TrackedOrder {
                        venue: cfg.primary_venue,
                        symbol,
                        order_id: oid.clone(),
                        client_order_id: norm_cloid.clone(),
                        side: exit_side,
                        price: px,
                        qty,
                        reduce_only: true,
                        is_hedge: false,
                        is_exit: true,
                        is_chase_maker: false,
                        placed_ts_ms: now,
                        recorded_filled_qty: 0.0,
                    });
                }
            }
            self.replay_buffered_fills(
                cfg.primary_venue,
                &oid,
                &[cloid.as_str(), norm_cloid.as_str()],
            )
            .await;
        } else {
            self.owned_orders_by_cloid.remove(&(cfg.primary_venue, cloid));
        }
    }

    async fn tick_escaping(&mut self, task_id: &str) {
        let now = now_ms();
        let escape_plan = {
            let Some(tr) = self.tasks.get_mut(task_id) else {
                return;
            };
            let Some(ref mut ac) = tr.active_cycle else {
                return;
            };
            if now < ac.next_escape_retry_ms {
                return;
            }
            let cfg = tr.stored.config.clone();
            let prev = ac.active_order.take();
            let p_rem = (ac.cycle.primary_entry_qty - ac.cycle.primary_exit_qty).max(0.0);
            let h_rem = (ac.cycle.hedge_entry_qty - ac.cycle.hedge_exit_qty).max(0.0);
            let p_dust = Self::qty_step_for(&self.specs, cfg.primary_venue, &ac.cycle.symbol);
            let h_dust = Self::qty_step_for(&self.specs, cfg.hedge_venue, &ac.cycle.symbol);
            (
                prev,
                cfg,
                ac.cycle.cycle_id.clone(),
                ac.cycle.symbol.clone(),
                ac.cycle.primary_side,
                if p_rem >= p_dust { p_rem } else { 0.0 },
                if h_rem >= h_dust { h_rem } else { 0.0 },
                p_dust,
                h_dust,
                ac.escape_attempts,
            )
        };

        let (prev, cfg, cycle_id, symbol, primary_side, mut p_rem, mut h_rem, p_dust, h_dust, attempts) =
            escape_plan;
        if let Some(o) = prev {
            self.cancel_tracked_order(&o).await;
        }

        // Periodically verify live exchange positions during escape so a missed WS close fill
        // (e.g. Lighter-RH WS drop during reduce-only IOC) reconciles and settles cleanly instead
        // of hammering reduce-only IOCs and exhausting venue pacer limits!
        if attempts > 0 && attempts % ESCAPE_RECONCILE_EVERY == 0 && (p_rem > 0.0 || h_rem > 0.0) {
            if p_rem > 0.0 {
                if let Some(v) = self.venues.get(&cfg.primary_venue).cloned() {
                    if let Ok(snap) = v.fetch_account_snapshot().await {
                        let live_qty = snap
                            .positions
                            .iter()
                            .find(|p| p.symbol == symbol)
                            .map(|p| p.qty)
                            .unwrap_or(0.0);
                        let open_same_dir = live_qty * primary_side.sign();
                        self.accounts.insert(cfg.primary_venue, snap);
                        if open_same_dir < p_dust {
                            info!(
                                "[vol-engine] [{}] escape reconcile: primary {} confirmed flat for {} (live={:.6}) -> clearing remaining {:.6}",
                                task_id, cfg.primary_venue, symbol, live_qty, p_rem
                            );
                            if let Some(tr) = self.tasks.get_mut(task_id) {
                                if let Some(ref mut ac) = tr.active_cycle {
                                    let missing_p =
                                        (ac.cycle.primary_entry_qty - ac.cycle.primary_exit_qty).max(0.0);
                                    let est_px = self
                                        .bbos
                                        .read()
                                        .get(&(cfg.primary_venue, symbol.clone()))
                                        .filter(|b| b.is_valid())
                                        .map(|b| b.mid())
                                        .or_else(|| {
                                            (ac.cycle.hedge_exit_qty > 1e-12)
                                                .then(|| ac.cycle.hedge_exit_notional / ac.cycle.hedge_exit_qty)
                                        })
                                        .or_else(|| {
                                            (ac.cycle.primary_entry_qty > 1e-12)
                                                .then(|| ac.cycle.primary_entry_notional / ac.cycle.primary_entry_qty)
                                        })
                                        .unwrap_or(0.0);
                                    ac.cycle.primary_exit_qty = ac.cycle.primary_entry_qty;
                                    ac.cycle.primary_exit_notional += missing_p * est_px;
                                    let _ = self.store.upsert_cycle(&ac.cycle);
                                }
                            }
                            p_rem = 0.0;
                        }
                    }
                }
            }
            if h_rem > 0.0 {
                if let Some(v) = self.venues.get(&cfg.hedge_venue).cloned() {
                    if let Ok(snap) = v.fetch_account_snapshot().await {
                        let live_qty = snap
                            .positions
                            .iter()
                            .find(|p| p.symbol == symbol)
                            .map(|p| p.qty)
                            .unwrap_or(0.0);
                        let open_same_dir = live_qty * primary_side.opposite().sign();
                        self.accounts.insert(cfg.hedge_venue, snap);
                        if open_same_dir < h_dust {
                            info!(
                                "[vol-engine] [{}] escape reconcile: hedge {} confirmed flat for {} (live={:.6}) -> clearing remaining {:.6}",
                                task_id, cfg.hedge_venue, symbol, live_qty, h_rem
                            );
                            if let Some(tr) = self.tasks.get_mut(task_id) {
                                if let Some(ref mut ac) = tr.active_cycle {
                                    let missing_h =
                                        (ac.cycle.hedge_entry_qty - ac.cycle.hedge_exit_qty).max(0.0);
                                    let est_px = self
                                        .bbos
                                        .read()
                                        .get(&(cfg.hedge_venue, symbol.clone()))
                                        .filter(|b| b.is_valid())
                                        .map(|b| b.mid())
                                        .or_else(|| {
                                            (ac.cycle.primary_exit_qty > 1e-12)
                                                .then(|| ac.cycle.primary_exit_notional / ac.cycle.primary_exit_qty)
                                        })
                                        .or_else(|| {
                                            (ac.cycle.hedge_entry_qty > 1e-12)
                                                .then(|| ac.cycle.hedge_entry_notional / ac.cycle.hedge_entry_qty)
                                        })
                                        .unwrap_or(0.0);
                                    ac.cycle.hedge_exit_qty = ac.cycle.hedge_entry_qty;
                                    ac.cycle.hedge_exit_notional += missing_h * est_px;
                                    let _ = self.store.upsert_cycle(&ac.cycle);
                                }
                            }
                            h_rem = 0.0;
                        }
                    }
                }
            }
        }

        if p_rem <= 0.0 && h_rem <= 0.0 {
            if let Some(tr) = self.tasks.get_mut(task_id) {
                if let Some(ref mut ac) = tr.active_cycle {
                    ac.cycle.phase = CyclePhase::Settled;
                    ac.cycle.settled_ts_ms = Some(now);
                    if ac.cycle.close_reason.is_none() {
                        ac.cycle.close_reason = Some("escaped_flat".into());
                    }
                    ac.cycle.recompute_attribution(None);
                    let _ = self.store.upsert_cycle(&ac.cycle);
                    tr.active_cycle = None;
                    if tr.stored.status == TaskStatus::Stopping {
                        tr.stored.status = TaskStatus::Stopped;
                        let _ = self.store.upsert_task(&tr.stored);
                    }
                }
            }
            self.refresh_task_stats();
            let _ = self.store.compute_and_write_venue_ledger();
            return;
        }

        let mut any_error = false;
        if p_rem > 0.0 {
            let p_spec = self.specs.read().get(&(cfg.primary_venue, symbol.clone())).cloned();
            let p_bbo = self.bbos.read().get(&(cfg.primary_venue, symbol.clone())).copied();
            if let (Some(spec), Some(bbo)) = (p_spec, p_bbo) {
                let side = primary_side.opposite();
                let px = compute_ioc_price(&spec, &bbo, side, cfg.ioc_slippage_bps * 1.5);
                let cloid = make_vol_cloid(&cfg.id, now_ms(), "ep");
                let owner = OrderOwnership {
                    task_id: task_id.to_string(),
                    cycle_id: cycle_id.clone(),
                    symbol: symbol.clone(),
                    side,
                    is_hedge: false,
                    is_exit: true,
                };
                self.register_owned_order(cfg.primary_venue, None, &[cloid.as_str()], owner.clone());
                let v = self.venues.get(&cfg.primary_venue).unwrap().clone();
                let out = v
                    .place_limit(PlaceLimitReq {
                        symbol: symbol.clone(),
                        side,
                        price: px,
                        qty: p_rem,
                        policy: OrderPolicy::Ioc,
                        reduce_only: true,
                        client_order_id: cloid.clone(),
                    })
                    .await;
                if out.accepted {
                    let oid = out.order_id.unwrap_or_else(|| cloid.clone());
                    let norm_cloid = out.client_order_id.clone();
                    self.register_owned_order(
                        cfg.primary_venue,
                        Some(&oid),
                        &[cloid.as_str(), norm_cloid.as_str()],
                        owner,
                    );
                    self.replay_buffered_fills(
                        cfg.primary_venue,
                        &oid,
                        &[cloid.as_str(), norm_cloid.as_str()],
                    )
                    .await;
                } else {
                    any_error = true;
                    self.owned_orders_by_cloid
                        .remove(&(cfg.primary_venue, cloid));
                    warn!(
                        "[vol-engine] [{}] primary escape IOC error: {:?}",
                        task_id, out.error
                    );
                }
            }
        }
        if h_rem > 0.0 {
            self.fire_hedge_ioc(task_id, h_rem, primary_side, true).await;
            if let Some(tr) = self.tasks.get_mut(task_id) {
                if let Some(ref mut ac) = tr.active_cycle {
                    if ac.next_hedge_retry_ms > now_ms() {
                        ac.next_escape_retry_ms = ac.next_escape_retry_ms.max(ac.next_hedge_retry_ms);
                    }
                }
            }
        }
        if let Some(tr) = self.tasks.get_mut(task_id) {
            if let Some(ref mut ac) = tr.active_cycle {
                ac.escape_attempts = ac.escape_attempts.saturating_add(1);
                if any_error && !self.sim_mode {
                    ac.consecutive_escape_errors += 1;
                    let backoff_ms = if ac.consecutive_escape_errors >= 10 {
                        60_000
                    } else {
                        (1_000u64 << ac.consecutive_escape_errors.min(4)).min(15_000) as i64
                    };
                    ac.next_escape_retry_ms = ac.next_escape_retry_ms.max(now_ms() + backoff_ms);
                } else if !self.sim_mode {
                    ac.next_escape_retry_ms =
                        ac.next_escape_retry_ms.max(now_ms() + ESCAPE_INFLIGHT_GRACE_MS);
                }
            }
        }
    }

    pub(crate) async fn replay_buffered_fills(&mut self, venue: VenueId, order_id: &str, cloids: &[&str]) {
        let mut matched = Vec::new();
        let mut keep = VecDeque::new();
        while let Some((t, f)) = self.unmatched_recent_fills.pop_front() {
            let id_match = f.order_id == order_id;
            let cloid_match = f
                .client_order_id
                .as_deref()
                .map(|fc| cloids.iter().any(|c| !c.is_empty() && *c == fc))
                .unwrap_or(false);
            if f.venue == venue && (id_match || cloid_match) {
                matched.push(f);
            } else {
                keep.push_back((t, f));
            }
        }
        self.unmatched_recent_fills = keep;
        for f in matched {
            Box::pin(self.handle_fill(f)).await;
        }
    }

    /// Cancel a tracked order and return `true` ONLY when cancellation (or absence on exchange)
    /// is confirmed; returns `false` if cancel failed AND order cannot be verified absent.
    /// Does NOT delete from persistent `tracked_orders`: M5 callers MUST reconcile per-order fills
    /// via `reconcile_closed_mm_order()` before removing persistent order ownership!
    pub(crate) async fn cancel_tracked_order(&self, ord: &TrackedOrder) -> bool {
        if self.risk.dry_run {
            return true;
        }
        let Some(v) = self.venues.get(&ord.venue) else {
            return false;
        };
        match v
            .cancel_order(&ord.symbol, &ord.order_id, Some(&ord.client_order_id))
            .await
        {
            Ok(()) => true,
            Err(e) => {
                warn!(
                    "[vol-engine] cancel_order {} {} ({}) warning: {}",
                    ord.venue, ord.symbol, ord.order_id, e
                );
                // Reconcile against live exchange open orders: only treat as cleared if confirmed gone!
                match v.fetch_open_orders(Some(&ord.symbol)).await {
                    Ok(orders) => !orders.iter().any(|o| {
                        o.order_id == ord.order_id
                            || o.client_order_id.as_deref() == Some(ord.client_order_id.as_str())
                    }),
                    Err(re) => {
                        warn!(
                            "[vol-engine] open_orders verify after cancel failure {} {} ({}): {}",
                            ord.venue, ord.symbol, ord.order_id, re
                        );
                        false
                    }
                }
            }
        }
    }

    pub(crate) fn qty_step_for(specs: &SharedSpecs, venue: VenueId, symbol: &str) -> f64 {
        specs
            .read()
            .get(&(venue, symbol.to_string()))
            .map(|s| s.qty_step * 0.5)
            .unwrap_or(1e-7)
    }

    fn leader_or_hedge_mid(bbos_lock: &SharedBbos, symbol: &str, hedge_venue: VenueId) -> Option<f64> {
        let bbos = bbos_lock.read();
        bbos.get(&(VenueId::BinanceF, symbol.to_string()))
            .or_else(|| bbos.get(&(hedge_venue, symbol.to_string())))
            .filter(|b| b.is_valid())
            .map(|b| b.mid())
    }

    pub(crate) fn set_task_note(&mut self, task_id: &str, note: String) {
        if let Some(tr) = self.tasks.get_mut(task_id) {
            tr.last_note = Some(note);
        }
    }

    /// Midnight of the current CST (UTC+8) day in epoch milliseconds, matching arb & ledger dashboards.
    fn cst_today_start_ms() -> i64 {
        let cst_offset_ms: i64 = 8 * 3_600 * 1_000;
        let now_cst = Utc::now() + chrono::Duration::hours(8);
        let midnight_cst_as_utc = now_cst
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis();
        midnight_cst_as_utc - cst_offset_ms
    }

    pub(crate) fn refresh_task_stats(&mut self) {
        let today_start_ms = Self::cst_today_start_ms();
        let task_ids: Vec<String> = self.tasks.keys().cloned().collect();
        for tid in task_ids {
            let recent = self
                .store
                .load_recent_filled_cycles(Some(&tid), None, 200)
                .unwrap_or_default();
            let today_cycles: Vec<CycleRecord> = recent
                .iter()
                .filter(|c| c.started_ts_ms >= today_start_ms)
                .cloned()
                .collect();
            let today_sum = AttributionSummary::from_cycles(&today_cycles);

            if let Some(tr) = self.tasks.get_mut(&tid) {
                let reset_ts = tr.stored.wear_reset_ts_ms;
                let wear_cycles: Vec<CycleRecord> = if reset_ts > 0 {
                    recent
                        .iter()
                        .filter(|c| c.started_ts_ms >= reset_ts)
                        .cloned()
                        .collect()
                } else {
                    recent.clone()
                };
                let (win_vol, wear_bps, _, cnt) =
                    evaluate_rolling_wear(&wear_cycles, tr.stored.config.rolling_wear_window_usd);
                tr.rolling_window_vol_usd = win_vol;
                tr.rolling_wear_bps = wear_bps;
                tr.today_target_vol_usd = today_sum.target_volume_usd;
                tr.today_net_pnl_usd = today_sum.net_pnl_usd;

                // Evaluate rolling wear circuit breaker once at least 3 cycles or >=25% of window settled
                let min_trigger_vol = tr.stored.config.rolling_wear_window_usd * 0.25;
                if (cnt >= 3 || win_vol >= min_trigger_vol) && tr.stored.status == TaskStatus::Running {
                    if wear_bps >= tr.stored.config.rolling_wear_halt_bps {
                        let msg = format!(
                            "Rolling wear {:.2}bp >= halt {:.2}bp (window=${:.0}) -> HALTED_WEAR",
                            wear_bps, tr.stored.config.rolling_wear_halt_bps, win_vol
                        );
                        warn!("[vol-engine] [{}] {}", tid, msg);
                        tr.stored.status = TaskStatus::HaltedWear;
                        tr.stored.status_reason = Some(msg.clone());
                        let _ = self.store.upsert_task(&tr.stored);
                        self.store.log_event("WARN", Some(&tid), &msg);
                        let alert = format!(
                            "🛑 [刷量磨损熔断停机] {} ({})\n{}\n今日有效量 ${:.0} · 今日净损益 ${:+.2}",
                            tr.stored.config.name,
                            tid,
                            msg,
                            tr.today_target_vol_usd,
                            tr.today_net_pnl_usd
                        );
                        self.notify_telegram("vol.halt_wear", alert);
                    } else if wear_bps >= tr.stored.config.rolling_wear_warn_bps {
                        tr.wear_widen_bps = 0.8;
                    } else {
                        tr.wear_widen_bps = 0.0;
                    }
                }
            }
        }
        // Refresh cached global today & all-time summaries without unfilled-row truncation!
        let all = self.store.load_all_cycles().unwrap_or_default();
        let today: Vec<CycleRecord> = all
            .iter()
            .filter(|c| c.started_ts_ms >= today_start_ms)
            .cloned()
            .collect();
        self.cached_today_summary = AttributionSummary::from_cycles(&today);
        self.cached_all_time_summary = AttributionSummary::from_cycles(&all);
        self.cached_summaries_day_ms = today_start_ms;
    }

    pub(crate) fn compute_summaries(&self) -> (AttributionSummary, AttributionSummary) {
        (
            self.cached_today_summary.clone(),
            self.cached_all_time_summary.clone(),
        )
    }

    fn compute_active_oi(&self) -> (f64, f64, f64) {
        let mut active: Vec<CycleRecord> = self
            .tasks
            .values()
            .filter_map(|t| t.active_cycle.as_ref().map(|a| a.cycle.clone()))
            .collect();
        for t in self.tasks.values() {
            for mm in t.mm_syms.values() {
                if let Some(ref cyc) = mm.active_cycle {
                    active.push(cyc.clone());
                }
            }
        }
        VolStore::summarize_open_oi(&active)
    }

    fn make_task_view(tr: &TaskRuntime, now: i64) -> TaskView {
        let cd_rem = ((tr.cooldown_until_ms - now) / 1000).max(0);
        let active_cycle = tr.active_cycle.as_ref().map(|a| a.cycle.clone()).or_else(|| {
            tr.mm_syms
                .values()
                .find_map(|m| m.active_cycle.as_ref().cloned())
        });
        let active_order = tr
            .active_cycle
            .as_ref()
            .and_then(|a| a.active_order.clone())
            .or_else(|| {
                tr.mm_syms
                    .values()
                    .find_map(|m| m.bid_order.clone().or_else(|| m.ask_order.clone()))
            });
        let mut pending_confirm_orders = Vec::new();
        for mm in tr.mm_syms.values() {
            pending_confirm_orders.extend(mm.pending_confirm_orders.iter().cloned());
        }
        TaskView {
            config: tr.stored.config.clone(),
            status: tr.stored.status,
            status_reason: tr.stored.status_reason.clone(),
            active_cycle,
            active_order,
            rolling_wear_bps: tr.rolling_wear_bps,
            rolling_window_vol_usd: tr.rolling_window_vol_usd,
            today_target_vol_usd: tr.today_target_vol_usd,
            today_net_pnl_usd: tr.today_net_pnl_usd,
            wear_widen_bps: tr.wear_widen_bps,
            cooldown_remaining_secs: cd_rem,
            last_note: tr.last_note.clone(),
            pending_confirm_orders,
        }
    }

    fn publish_snapshot(&self) {
        let now = now_ms();
        let (today_summary, all_time_summary) = self.compute_summaries();
        let (active_bulk_oi_usd, active_arcus_oi_usd, active_popdex_oi_usd) =
            self.compute_active_oi();

        let mut venues_view = Vec::new();
        for (vid, v) in &self.venues {
            let acc = self.accounts.get(vid);
            venues_view.push(VenueHealthView {
                venue: *vid,
                configured: v.has_credentials(),
                stream_healthy: v.is_stream_healthy(),
                equity_usd: acc.map(|a| a.equity_usd).unwrap_or(0.0),
                free_margin_usd: acc.map(|a| a.free_margin_usd).unwrap_or(0.0),
                free_margin_ratio: acc.map(|a| a.free_margin_ratio()).unwrap_or(0.0),
                open_positions_count: acc.map(|a| a.positions.len()).unwrap_or(0),
                pacer: v.pacer_stats(),
                today_volume_usd: today_summary.venue_volume(*vid),
                all_time_volume_usd: all_time_summary.venue_volume(*vid),
            });
        }
        venues_view.sort_by_key(|v| match v.venue {
            VenueId::PopDex => 0,
            VenueId::Bulk => 1,
            VenueId::Arcus => 2,
            VenueId::Lighter => 3,
            VenueId::LighterRh => 4,
            _ => 5,
        });

        let mut tasks_view: Vec<TaskView> = self
            .tasks
            .values()
            .map(|tr| Self::make_task_view(tr, now))
            .collect();
        tasks_view.sort_by(|a, b| a.config.id.cmp(&b.config.id));

        // Score standard candidate symbols for dashboard visibility
        let fx_bps = self.usdg_fx.stable_fx_bps(now);
        let mut symbol_scores = Vec::new();
        let mut seen_pairs: HashSet<(VenueId, VenueId, String)> = HashSet::new();
        let bbos = self.bbos.read();
        for tr in self.tasks.values() {
            let cfg = &tr.stored.config;
            for sym in cfg.canonical_symbols() {
                if !seen_pairs.insert((cfg.primary_venue, cfg.hedge_venue, sym.clone())) {
                    continue;
                }
                let conflict =
                    self.candidate_conflict(&cfg.id, cfg.primary_venue, cfg.hedge_venue, &sym);
                let pb = bbos.get(&(cfg.primary_venue, sym.clone()));
                let hb = bbos.get(&(cfg.hedge_venue, sym.clone()));
                let eq_basis_bps =
                    self.effective_pair_basis_bps(cfg.primary_venue, cfg.hedge_venue, &sym, now);
                let stale_pen = self
                    .stale_quotes
                    .penalty_points(cfg.primary_venue, &sym, now);
                symbol_scores.push(score_symbol(
                    &sym,
                    cfg.primary_venue,
                    cfg.hedge_venue,
                    pb,
                    hb,
                    eq_basis_bps,
                    self.toxic.short_vol_bps(&sym),
                    self.markout.ewma_bps(cfg.primary_venue, &sym, now),
                    stale_pen,
                    conflict,
                ));
            }
        }
        drop(bbos);
        symbol_scores.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let mut snap = self.snapshot.write();
        snap.dry_run = self.risk.dry_run;
        snap.sim_mode = self.sim_mode;
        snap.binance_leader_healthy = self
            .binance_leader
            .as_ref()
            .map(|l| l.is_healthy())
            .unwrap_or(false);
        snap.us_equity_session = UsEquitySession::now();
        snap.usdg_fx_bps = fx_bps;
        snap.active_bulk_oi_usd = active_bulk_oi_usd;
        snap.active_arcus_oi_usd = active_arcus_oi_usd;
        snap.active_popdex_oi_usd = active_popdex_oi_usd;
        snap.today_summary = today_summary;
        snap.all_time_summary = all_time_summary;
        snap.global_daily_burn_cap_usd = self.risk.max_global_daily_burn_usd;
        snap.venues = venues_view;
        snap.tasks = tasks_view;
        snap.conflicts = self.guard.list_conflicts();
        snap.symbol_scores = symbol_scores;
        snap.updated_ts_ms = now;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vol_core::DirectionPolicy;
    use vol_venues::SimVenue;

    async fn setup_sim_engine(
        fee_a_maker: f64,
        fee_b_maker: f64,
        fee_b_taker: f64,
    ) -> (VolEngine, EngineHandle, Arc<SimVenue>, Arc<SimVenue>, watch::Sender<bool>) {
        let specs: SharedSpecs = Arc::new(RwLock::new(HashMap::new()));
        let bbos: SharedBbos = Arc::new(RwLock::new(HashMap::new()));
        let sim_a = Arc::new(SimVenue::new(
            VenueId::SimA,
            2000.0,
            fee_a_maker,
            3.5,
            specs.clone(),
            bbos.clone(),
        ));
        let sim_b = Arc::new(SimVenue::new(
            VenueId::SimB,
            2000.0,
            fee_b_maker,
            fee_b_taker,
            specs.clone(),
            bbos.clone(),
        ));
        sim_a.load_markets().await.unwrap();
        sim_b.load_markets().await.unwrap();

        let mut venues: HashMap<VenueId, Arc<dyn VolVenue>> = HashMap::new();
        venues.insert(VenueId::SimA, sim_a.clone());
        venues.insert(VenueId::SimB, sim_b.clone());

        let store = Arc::new(VolStore::open_in_memory().unwrap());
        let risk = GlobalRiskConfig {
            dry_run: false,
            static_exclusions: vec![],
            ..GlobalRiskConfig::default()
        };

        let (engine, handle) = VolEngine::new(
            venues,
            None,
            specs,
            bbos,
            store,
            risk,
            true,
            15,
            Some(42),
        )
        .unwrap();

        let (sd_tx, sd_rx) = watch::channel(false);
        tokio::spawn({
            let a = sim_a.clone();
            let tx = engine.event_sender();
            let rx = sd_rx.clone();
            async move { a.start_streams(vec!["ETH".into()], tx, rx).await }
        });
        tokio::spawn({
            let b = sim_b.clone();
            let tx = engine.event_sender();
            let rx = sd_rx.clone();
            async move { b.start_streams(vec!["ETH".into()], tx, rx).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        (engine, handle, sim_a, sim_b, sd_tx)
    }

    fn base_sim_task(id: &str, symbols: Vec<&str>) -> VolTaskConfig {
        VolTaskConfig {
            id: id.into(),
            name: "Sim Bulk<->Arcus".into(),
            mode: VolMode::CrossMakerMaker,
            asset_class: AssetClass::Crypto,
            primary_venue: VenueId::SimA,
            hedge_venue: VenueId::SimB,
            count_hedge_as_target: true,
            symbols: symbols.into_iter().map(String::from).collect(),
            notional_per_cycle_usd: 300.0,
            size_jitter_pct: 0.0,
            daily_target_volume_usd: 100_000.0,
            daily_burn_cap_usd: 50.0,
            rolling_wear_warn_bps: 2.2,
            rolling_wear_halt_bps: 3.5,
            rolling_wear_window_usd: 10_000.0,
            hold_min_secs: 0,
            hold_max_secs: 0,
            cooldown_min_secs: 0,
            cooldown_max_secs: 0,
            entry_offset_bps: 0.0,
            max_entry_adverse_basis_bps: 5.0,
            exit_start_edge_bps: 0.0,
            exit_end_edge_bps: 0.0,
            chase_timeout_ms: 80,
            chase_adverse_bps: 2.0,
            toxic_jump_bps: 1.8,
            equity_jump_pull_bps: 4.5,
            eod_flatten_equity: true,
            ioc_slippage_bps: 25.0,
            max_order_age_secs: 120,
            direction_policy: DirectionPolicy::PrimaryLong,
            min_funding_carry_apr_pct: 0.0,
            carry_extend_hold_max_secs: 0,
            leverage: 4,
            max_concurrent_cycles: 1,
            require_zero_fee_hedge: false,
            entry_fair_pull_bps: 0.0,
            entry_requote_ms: 3_500,
            mm_max_pos_notional_usd: 600.0,
            mm_min_spread_bps: 0.8,
            mm_edge_bps: 1.5,
            mm_inv_skew_bps: 4.0,
            mm_lag_arm_bps: 0.0,
            mm_min_requote_ms: 2_000,
            mm_deadband_bps: 0.8,
            mm_hard_stop_bps: 45.0,
            mm_exit_tighten_secs: 60,
        }
    }

    #[tokio::test]
    async fn full_m2_maker_maker_cycle_achieves_low_wear() {
        // SimA (Bulk 0bp maker) <-> SimB (Arcus 1.5bp maker)
        let (mut engine, handle, sim_a, sim_b, _sd) = setup_sim_engine(0.0, 1.5, 4.5).await;
        let mut cfg = base_sim_task("t-m2", vec!["ETH"]);
        cfg.cooldown_min_secs = 60;
        cfg.cooldown_max_secs = 60;
        engine.create_task_inner(cfg, true).unwrap();
        engine.reconcile_all().await;

        // Tick 1: places PostOnly entry on SimA
        engine.step_once_for_test().await;
        assert_eq!(sim_a.open_order_count(), 1);

        // Primary entry fills -> immediately places PostOnly chase on SimB
        sim_a.force_fill_resting("ETH");
        engine.step_once_for_test().await;
        assert_eq!(sim_b.open_order_count(), 1);

        // Hedge chase fills as Maker -> enters Holding (hold_secs=0) -> next tick QuotingExit
        sim_b.force_fill_resting("ETH");
        engine.step_once_for_test().await;
        engine.step_once_for_test().await; // Holding -> QuotingExit
        engine.step_once_for_test().await; // places Exit PostOnly on SimA
        assert_eq!(sim_a.open_order_count(), 1);

        // Primary exit fills -> places Exit Hedge chase on SimB
        sim_a.force_fill_resting("ETH");
        engine.step_once_for_test().await;
        assert_eq!(sim_b.open_order_count(), 1);

        // Hedge exit fills as Maker -> Cycle SETTLED!
        sim_b.force_fill_resting("ETH");
        engine.step_once_for_test().await;

        let cycles = handle.store.load_recent_cycles(Some("t-m2"), None, 10).unwrap();
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].phase, CyclePhase::Settled);
        assert!(cycles[0].entry_hedge_was_maker);
        assert!(cycles[0].exit_hedge_was_maker);
        assert_eq!(cycles[0].chase_escape_count, 0);
        // Combined 0bp + 1.5bp across 2x target volume => wear ~0.75bp (plus tiny half-spread offset <= 1.2bp)
        assert!(cycles[0].wear_bps < 1.2, "expected <1.2bp, got {:.3}bp", cycles[0].wear_bps);
        // Both venues flat after cycle!
        assert!(sim_a.fetch_account_snapshot().await.unwrap().positions.is_empty());
        assert!(sim_b.fetch_account_snapshot().await.unwrap().positions.is_empty());
    }

    #[tokio::test]
    async fn m2_chase_timeout_triggers_ioc_escape_valve() {
        let (mut engine, handle, sim_a, sim_b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
        // Block Maker fills on SimB so chase MUST time out and escape via IOC!
        sim_b.set_block_maker_fills(true);
        engine
            .create_task_inner(base_sim_task("t-esc", vec!["ETH"]), true)
            .unwrap();
        engine.reconcile_all().await;

        engine.step_once_for_test().await;
        sim_a.force_fill_resting("ETH");
        engine.step_once_for_test().await; // starts chase on SimB
        assert_eq!(sim_b.open_order_count(), 1);

        tokio::time::sleep(Duration::from_millis(100)).await;
        engine.step_once_for_test().await; // timeout -> cancels chase, fires IOC!
        engine.step_once_for_test().await; // processes IOC fill -> Holding!

        let cycles = handle.store.load_recent_cycles(Some("t-esc"), None, 10).unwrap();
        assert_eq!(cycles.len(), 1);
        assert!(cycles[0].chase_escape_count >= 1);
        assert!(!cycles[0].entry_hedge_was_maker);
        assert_eq!(sim_b.open_order_count(), 0);
        assert_eq!(sim_b.fetch_account_snapshot().await.unwrap().positions.len(), 1);
    }

    #[tokio::test]
    async fn shared_account_guard_skips_foreign_occupied_symbols() {
        let (mut engine, handle, sim_a, sim_b, _sd) = setup_sim_engine(0.0, 1.5, 4.5).await;
        // Inject foreign grid position on BTC and foreign arb order on SOL
        sim_a.inject_foreign_position("BTC", 0.05);
        sim_b.inject_foreign_order("SOL", "arb_ord_99", Side::Buy, 179.0, 1.0);

        engine
            .create_task_inner(base_sim_task("t-safe", vec!["BTC", "SOL", "ETH"]), true)
            .unwrap();
        engine.reconcile_all().await;
        engine.step_once_for_test().await;

        let cycles = handle.store.load_recent_cycles(Some("t-safe"), None, 10).unwrap();
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].symbol, "ETH", "must skip foreign BTC and SOL and pick ETH!");
    }

    #[tokio::test]
    async fn rolling_wear_circuit_breaker_halts_bleeding_task() {
        let (mut engine, handle, _sim_a, _sim_b, _sd) = setup_sim_engine(0.0, 1.5, 4.5).await;
        let cfg = base_sim_task("t-halt", vec!["ETH"]);
        engine.create_task_inner(cfg.clone(), true).unwrap();

        // Persist 3 high-wear settled cycles (~6bp wear > 3.5bp halt)
        for i in 1..=3 {
            let mut c = CycleRecord::new(format!("bad-{i}"), &cfg, "ETH".into(), Side::Buy, 0.1, 60, now_ms());
            c.phase = CyclePhase::Settled;
            c.settled_ts_ms = Some(now_ms());
            c.target_volume_usd = 1200.0;
            c.net_pnl_usd = -0.72; // 6.0 bp wear!
            c.wear_bps = 6.0;
            c.cpm_usd_per_m = 600.0;
            handle.store.upsert_cycle(&c).unwrap();
        }
        engine.refresh_task_stats();
        let tr = engine.tasks.get("t-halt").unwrap();
        assert_eq!(tr.stored.status, TaskStatus::HaltedWear);
    }

    #[tokio::test]
    async fn us_equity_mutual_hard_pull_cancels_threatened_entry_quote() {
        let (mut engine, _handle, sim_a, sim_b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
        let mut cfg = base_sim_task("t-eq", vec!["ETH"]);
        cfg.asset_class = AssetClass::UsEquity;
        cfg.equity_jump_pull_bps = 4.0;
        cfg.direction_policy = DirectionPolicy::PrimaryLong;
        engine.create_task_inner(cfg, true).unwrap();
        engine.reconcile_all().await;

        // Tick 1: places Buy entry quote on SimA
        engine.step_once_for_test().await;
        assert_eq!(sim_a.open_order_count(), 1);

        // Sudden -6bp drop on hedge venue SimB threatens Buy quote on SimA -> mutual hard-pull!
        sim_b.push_bbo("ETH", 3000.0, 3000.1, 0.0);
        engine.step_once_for_test().await;
        sim_b.push_bbo("ETH", 2998.0, 2998.1, 0.0);
        engine.step_once_for_test().await;
        assert_eq!(
            sim_a.open_order_count(),
            0,
            "US Equity mutual hard-pull must cancel threatened Buy quote on sharp drop!"
        );
    }

    #[tokio::test]
    async fn stale_fill_from_prior_cycle_never_corrupts_newer_cycle_and_flattens() {
        let (mut engine, handle, sim_a, _sim_b, _sd) = setup_sim_engine(0.0, 1.5, 4.5).await;
        engine
            .create_task_inner(base_sim_task("t-stale", vec!["ETH"]), true)
            .unwrap();
        engine.reconcile_all().await;

        // Tick 1 starts cycle 1 (ETH Buy on SimA)
        engine.step_once_for_test().await;
        assert_eq!(sim_a.open_order_count(), 1);
        let cur_cyc = engine
            .tasks
            .get("t-stale")
            .unwrap()
            .active_cycle
            .as_ref()
            .unwrap()
            .cycle
            .cycle_id
            .clone();

        // Simulate an old settled cycle's order (SOL Buy) registered under the same task
        engine.register_owned_order(
            VenueId::SimA,
            Some("old_sol_ord_3"),
            &["vol_old_sol_3"],
            OrderOwnership {
                task_id: "t-stale".into(),
                cycle_id: "vcyc_t-stale_old_3".into(),
                symbol: "SOL".into(),
                side: Side::Buy,
                is_hedge: false,
                is_exit: false,
            },
        );
        // Inject the SOL position on SimA so protective reduce-only IOC has something to flatten
        sim_a.inject_foreign_position("SOL", 4.0);

        // Late SOL fill arrives while task is on a newer ETH cycle
        engine
            .handle_fill(FillEvent {
                venue: VenueId::SimA,
                symbol: "SOL".into(),
                trade_id: "late_sol_fill_1".into(),
                order_id: "old_sol_ord_3".into(),
                client_order_id: Some("vol_old_sol_3".into()),
                side: Side::Buy,
                price: 180.0,
                qty: 4.0,
                fee_usd: 0.0,
                is_maker: true,
                ts_ms: now_ms(),
            })
            .await;

        // Active ETH cycle must remain 100% uncorrupted!
        let ac = engine
            .tasks
            .get("t-stale")
            .unwrap()
            .active_cycle
            .as_ref()
            .unwrap();
        assert_eq!(ac.cycle.cycle_id, cur_cyc);
        assert_eq!(ac.cycle.symbol, "ETH");
        assert_eq!(ac.cycle.phase, CyclePhase::QuotingEntry);
        assert!(ac.cycle.primary_entry_qty < 1e-12);

        // Protective reduce-only IOC must have flattened the orphan SOL position!
        let pos_after = sim_a.fetch_account_snapshot().await.unwrap().positions;
        assert!(
            pos_after.iter().all(|p| p.symbol != "SOL" || p.qty.abs() < 1e-9),
            "orphan SOL fill must be flattened immediately, found: {:?}",
            pos_after
        );

        // Error event must be persisted
        let events = handle.store.list_events(10).unwrap();
        assert!(events.iter().any(|e| e.message.contains("LATE/ORPHAN FILL")));
    }

    #[tokio::test]
    async fn fill_arriving_during_pending_cancel_is_caught_and_flattened_on_pause() {
        let (mut engine, _handle, sim_a, _sim_b, _sd) = setup_sim_engine(0.0, 1.5, 4.5).await;
        engine
            .create_task_inner(base_sim_task("t-race", vec!["ETH"]), true)
            .unwrap();
        engine.reconcile_all().await;

        // Start QuotingEntry on SimA
        engine.step_once_for_test().await;
        assert_eq!(sim_a.open_order_count(), 1);

        // Simulate live-mode pending cancel (flatten_requested=true, active_cycle preserved)
        {
            let tr = engine.tasks.get_mut("t-race").unwrap();
            let ac = tr.active_cycle.as_mut().unwrap();
            ac.entry_cancel_requested_ms = Some(now_ms());
            ac.entry_cancel_reason = Some("paused_before_fill".into());
            ac.flatten_requested = true;
            tr.stored.status = TaskStatus::Paused;
        }

        // Fill beats the cancel!
        sim_a.force_fill_resting("ETH");
        engine.step_once_for_test().await; // handle_fill -> Escaping; fast_tick -> tick_escaping fires IOC
        engine.step_once_for_test().await; // handle primary exit IOC fill -> Settled!

        assert!(engine.tasks.get("t-race").unwrap().active_cycle.is_none());
        assert!(
            sim_a.fetch_account_snapshot().await.unwrap().positions.is_empty(),
            "position filled during pending cancel must be flattened cleanly!"
        );
    }

    #[tokio::test]
    async fn normalized_cloid_matches_lighter_style_order_id_mismatch() {
        let (mut engine, _handle, sim_a, _sim_b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
        engine
            .create_task_inner(base_sim_task("t-lt", vec!["ETH"]), true)
            .unwrap();
        engine.reconcile_all().await;

        engine.step_once_for_test().await;
        sim_a.force_fill_resting("ETH");
        engine.step_once_for_test().await; // ChasingHedge on SimB

        // Register a Lighter-style normalized numeric client_order_id while order_id is a tx_hash
        let (cyc_id, qty) = {
            let ac = engine.tasks.get("t-lt").unwrap().active_cycle.as_ref().unwrap();
            (ac.cycle.cycle_id.clone(), ac.cycle.primary_entry_qty)
        };
        engine.register_owned_order(
            VenueId::SimB,
            Some("0xdeadbeef_tx_hash"),
            &["vol_t-lt_orig", "9876543210123"],
            OrderOwnership {
                task_id: "t-lt".into(),
                cycle_id: cyc_id,
                symbol: "ETH".into(),
                side: Side::Sell,
                is_hedge: true,
                is_exit: false,
            },
        );

        // Fill arrives with exchange order_index != tx_hash, matched via normalized numeric client_order_index!
        engine
            .handle_fill(FillEvent {
                venue: VenueId::SimB,
                symbol: "ETH".into(),
                trade_id: "lt_fill_1".into(),
                order_id: "55555".into(),
                client_order_id: Some("9876543210123".into()),
                side: Side::Sell,
                price: 3000.0,
                qty,
                fee_usd: 0.0,
                is_maker: true,
                ts_ms: now_ms(),
            })
            .await;

        let ac = engine.tasks.get("t-lt").unwrap().active_cycle.as_ref().unwrap();
        assert_eq!(ac.cycle.phase, CyclePhase::Holding);
        assert!((ac.cycle.hedge_entry_qty - qty).abs() < 1e-9);
    }

    #[tokio::test]
    async fn consecutive_hedge_errors_trigger_auto_escape_and_halt() {
        let (mut engine, _handle, sim_a, _sim_b, _sd) = setup_sim_engine(0.0, 1.5, 4.5).await;
        engine
            .create_task_inner(base_sim_task("t-err", vec!["ETH"]), true)
            .unwrap();
        engine.reconcile_all().await;

        // Primary entry fills -> ChasingHedge
        engine.step_once_for_test().await;
        sim_a.force_fill_resting("ETH");
        engine.step_once_for_test().await;

        // Trigger 5 consecutive hedge errors (e.g. HTTP 405 / API outage)
        for _ in 0..MAX_CONSECUTIVE_HEDGE_ERRORS {
            engine.record_hedge_error("t-err", "arcus HTTP 405");
        }
        {
            let tr = engine.tasks.get("t-err").unwrap();
            assert_eq!(tr.stored.status, TaskStatus::HaltedRisk);
            assert_eq!(tr.active_cycle.as_ref().unwrap().cycle.phase, CyclePhase::Escaping);
        }

        // Next ticks escape & flatten the unhedged primary leg back to zero!
        engine.step_once_for_test().await;
        engine.step_once_for_test().await;
        assert!(engine.tasks.get("t-err").unwrap().active_cycle.is_none());
        assert!(
            sim_a.fetch_account_snapshot().await.unwrap().positions.is_empty(),
            "primary leg must be flattened automatically after repeated hedge errors!"
        );
    }

    #[tokio::test]
    async fn partial_hedge_exit_updates_venue_ledger_immediately_and_flat_chasing_settles() {
        let (mut engine, _handle, sim_a, _sim_b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
        engine
            .create_task_inner(base_sim_task("t-sync", vec!["ETH"]), true)
            .unwrap();
        engine.reconcile_all().await;

        // Open full hedged position on SimA (long) + SimB (short)
        engine.step_once_for_test().await;
        sim_a.force_fill_resting("ETH");
        engine.step_once_for_test().await;
        let (cyc_id, qty) = {
            let ac = engine.tasks.get("t-sync").unwrap().active_cycle.as_ref().unwrap();
            (ac.cycle.cycle_id.clone(), ac.cycle.primary_entry_qty)
        };

        // Simulate Holding -> QuotingExit -> Primary exit filled -> ChasingExitHedge
        {
            let ac = engine.tasks.get_mut("t-sync").unwrap().active_cycle.as_mut().unwrap();
            ac.cycle.hedge_entry_qty = qty;
            ac.cycle.hedge_entry_notional = qty * 3000.0;
            ac.cycle.primary_exit_qty = qty;
            ac.cycle.primary_exit_notional = qty * 2980.0;
            ac.cycle.phase = CyclePhase::ChasingExitHedge;
        }
        // Register hedge exit order and send a partial fill (99% of qty, leaving dust >= step)
        let part_qty = (qty * 0.98 * 10_000.0).floor() / 10_000.0;
        engine.register_owned_order(
            VenueId::SimB,
            Some("hexit_1"),
            &["vol_hexit_1"],
            OrderOwnership {
                task_id: "t-sync".into(),
                cycle_id: cyc_id.clone(),
                symbol: "ETH".into(),
                side: Side::Buy,
                is_hedge: true,
                is_exit: true,
            },
        );
        engine
            .handle_fill(FillEvent {
                venue: VenueId::SimB,
                symbol: "ETH".into(),
                trade_id: "h_part_1".into(),
                order_id: "hexit_1".into(),
                client_order_id: Some("vol_hexit_1".into()),
                side: Side::Buy,
                price: 2980.0,
                qty: part_qty,
                fee_usd: 0.05,
                is_maker: true,
                ts_ms: now_ms(),
            })
            .await;

        // Venue ledger MUST immediately reflect realized profit (+$20/ETH * part_qty) even before final dust settles!
        let ledger = engine.store.compute_and_write_venue_ledger().unwrap();
        let sim_b = ledger.venues.get("sim_b").expect("sim_b entry");
        let expected_rpnl = (3000.0 - 2980.0) * part_qty;
        assert!(
            (sim_b.realized_price_pnl_usd - expected_rpnl).abs() < 1e-6,
            "partial hedge exit must persist immediately to venue-ledger: got {}, expected {}",
            sim_b.realized_price_pnl_usd,
            expected_rpnl
        );

        // Now mark remaining hedge qty flat while still in ChasingExitHedge -> next tick MUST settle cleanly!
        {
            let ac = engine.tasks.get_mut("t-sync").unwrap().active_cycle.as_mut().unwrap();
            ac.cycle.hedge_exit_qty = qty;
            ac.cycle.hedge_exit_notional = qty * 2980.0;
            ac.cycle.phase = CyclePhase::ChasingExitHedge;
        }
        engine.step_once_for_test().await;
        assert!(
            engine.tasks.get("t-sync").unwrap().active_cycle.is_none(),
            "flat cycle in ChasingExitHedge must auto-settle on next tick!"
        );
    }

    #[tokio::test]
    async fn over_hedge_escapes_and_exit_hedge_closes_full_open_qty() {
        let (mut engine, _handle, sim_a, sim_b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
        engine
            .create_task_inner(base_sim_task("t-over", vec!["ETH"]), true)
            .unwrap();
        engine.reconcile_all().await;

        // Open entry on SimA
        engine.step_once_for_test().await;
        sim_a.force_fill_resting("ETH");
        engine.step_once_for_test().await; // ChasingHedge
        let (cyc_id, qty) = {
            let ac = engine.tasks.get("t-over").unwrap().active_cycle.as_ref().unwrap();
            (ac.cycle.cycle_id.clone(), ac.cycle.primary_entry_qty)
        };

        // Case 1: Verify remaining_hedge_qty returns full h_open when primary is flat (no deadlock!)
        {
            let ac = engine.tasks.get_mut("t-over").unwrap().active_cycle.as_mut().unwrap();
            ac.cycle.hedge_entry_qty = qty * 2.0;
            ac.cycle.primary_exit_qty = qty;
            ac.cycle.hedge_exit_qty = qty;
            let p_dust = VolEngine::qty_step_for(&engine.specs, VenueId::SimA, "ETH");
            let rem = VolEngine::remaining_hedge_qty(&ac.cycle, true, p_dust);
            assert!(
                (rem - qty).abs() < 1e-9,
                "must close full remaining over-hedged qty {}, got {}",
                qty,
                rem
            );
            // Reset to test over-hedge detection in handle_fill
            ac.cycle.hedge_entry_qty = qty;
            ac.cycle.primary_exit_qty = 0.0;
            ac.cycle.hedge_exit_qty = 0.0;
            ac.cycle.phase = CyclePhase::Holding;
        }

        // Case 2: Second duplicate hedge fill arrives while Holding -> MUST trigger Escaping!
        engine.register_owned_order(
            VenueId::SimB,
            Some("dup_h2"),
            &["vol_dup_h2"],
            OrderOwnership {
                task_id: "t-over".into(),
                cycle_id: cyc_id,
                symbol: "ETH".into(),
                side: Side::Sell,
                is_hedge: true,
                is_exit: false,
            },
        );
        engine
            .handle_fill(FillEvent {
                venue: VenueId::SimB,
                symbol: "ETH".into(),
                trade_id: "dup_fill_2".into(),
                order_id: "dup_h2".into(),
                client_order_id: Some("vol_dup_h2".into()),
                side: Side::Sell,
                price: 3000.0,
                qty,
                fee_usd: 0.0,
                is_maker: false,
                ts_ms: now_ms(),
            })
            .await;

        let ac = engine.tasks.get("t-over").unwrap().active_cycle.as_ref().unwrap();
        assert_eq!(ac.cycle.phase, CyclePhase::Escaping);
        assert_eq!(ac.cycle.close_reason.as_deref(), Some("over_hedge_escape"));
        let _ = sim_b;
    }

    #[tokio::test]
    async fn escaping_reconciles_already_flat_hedge_and_settles() {
        let (mut engine, _handle, sim_a, sim_b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
        engine
            .create_task_inner(base_sim_task("t-esc", vec!["ETH"]), true)
            .unwrap();
        engine.reconcile_all().await;

        // Seed a cycle in Escaping where primary is flat and hedge is already flat on SimB
        // (simulating a missed Lighter-RH WS close fill during emergency flatten!)
        let cfg = engine.tasks.get("t-esc").unwrap().stored.config.clone();
        let mut cyc = CycleRecord::new("vcyc_esc_1".into(), &cfg, "ETH".into(), Side::Buy, 0.1, 60, now_ms());
        cyc.primary_entry_qty = 0.1;
        cyc.primary_entry_notional = 300.0;
        cyc.primary_exit_qty = 0.1;
        cyc.primary_exit_notional = 300.0;
        cyc.hedge_entry_qty = 0.2;
        cyc.hedge_entry_notional = 600.0;
        cyc.hedge_exit_qty = 0.0;
        cyc.phase = CyclePhase::Escaping;
        cyc.close_reason = Some("emergency_free_margin".into());
        let mut ac = ActiveCycleState::new(cyc, None, now_ms());
        ac.escape_attempts = ESCAPE_RECONCILE_EVERY;
        engine.tasks.get_mut("t-esc").unwrap().active_cycle = Some(ac);

        // Ensure SimB is actually flat on-chain
        assert!(sim_b.fetch_account_snapshot().await.unwrap().positions.is_empty());

        engine.tick_escaping("t-esc").await;
        assert!(
            engine.tasks.get("t-esc").unwrap().active_cycle.is_none(),
            "escape reconcile must settle cycle when exchange confirms flat!"
        );
        // Must backfill hedge_exit_notional so venue-ledger never records a fake +$600 windfall!
        let settled = engine.store.load_recent_cycles(Some("t-esc"), None, 5).unwrap();
        assert!(!settled.is_empty());
        assert!(
            (settled[0].hedge_exit_notional - 600.0).abs() < 10.0,
            "hedge_exit_notional must be backfilled near 600, got {}",
            settled[0].hedge_exit_notional
        );
        assert!(
            settled[0].net_pnl_usd.abs() < 10.0,
            "net_pnl_usd must not have fake notional windfall, got {}",
            settled[0].net_pnl_usd
        );
        let _ = sim_a;
    }

    #[tokio::test]
    async fn resuming_halted_wear_task_resets_rolling_wear_window() {
        let (mut engine, _handle, _sim_a, _sim_b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
        engine
            .create_task_inner(base_sim_task("t-resume", vec!["ETH"]), true)
            .unwrap();
        let cfg = engine.tasks.get("t-resume").unwrap().stored.config.clone();

        // Seed 3 historical high-wear cycles -> triggers HALTED_WEAR
        let old_ts = now_ms() - 60_000;
        for i in 0..3 {
            let mut cyc = CycleRecord::new(
                format!("old_cyc_{i}"),
                &cfg,
                "ETH".into(),
                Side::Buy,
                0.5,
                60,
                old_ts + i * 1000,
            );
            cyc.phase = CyclePhase::Settled;
            cyc.settled_ts_ms = Some(old_ts + i * 1000 + 500);
            cyc.target_volume_usd = 1000.0;
            cyc.net_pnl_usd = -1.5; // 15bp wear >> 3.5bp halt
            cyc.wear_bps = 15.0;
            engine.store.upsert_cycle(&cyc).unwrap();
        }
        engine.refresh_task_stats();
        assert_eq!(
            engine.tasks.get("t-resume").unwrap().stored.status,
            TaskStatus::HaltedWear
        );

        // Explicitly resume task -> must reset rolling wear window and NOT re-halt on old cycles!
        engine
            .set_task_status("t-resume", TaskStatus::Running, None)
            .unwrap();
        engine.refresh_task_stats();
        let tr = engine.tasks.get("t-resume").unwrap();
        assert_eq!(tr.stored.status, TaskStatus::Running);
        assert_eq!(tr.rolling_window_vol_usd, 0.0);
        // Historical PnL is STILL preserved in today_net_pnl_usd!
        assert!(tr.today_net_pnl_usd < -4.0);
    }

    #[tokio::test]
    async fn partial_exit_hedge_resumes_quoting_exit_without_deadlock() {
        let (mut engine, _handle, _sim_a, _sim_b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
        engine
            .create_task_inner(base_sim_task("t-part", vec!["ETH"]), true)
            .unwrap();
        engine.reconcile_all().await;

        // Reproduce arcus-rwa-0bp SPY partial exit rounding case:
        // p_entry=0.3367, p_exit=0.32069 (p_open=0.01601 >= dust),
        // h_entry=0.3367, h_exit=0.32070 (h_open=0.01600 >= dust, rem_qty=0 < dust)
        let cfg = engine.tasks.get("t-part").unwrap().stored.config.clone();
        let mut cyc = CycleRecord::new("vcyc_part_1".into(), &cfg, "ETH".into(), Side::Buy, 0.3367, 60, now_ms());
        cyc.primary_entry_qty = 0.3367;
        cyc.primary_exit_qty = 0.32069;
        cyc.hedge_entry_qty = 0.3367;
        cyc.hedge_exit_qty = 0.32070;
        cyc.phase = CyclePhase::ChasingExitHedge;
        engine.tasks.get_mut("t-part").unwrap().active_cycle =
            Some(ActiveCycleState::new(cyc, None, now_ms()));

        engine.drive_hedge_step("t-part", true).await;
        let ac = engine.tasks.get("t-part").unwrap().active_cycle.as_ref().unwrap();
        assert_eq!(
            ac.cycle.phase,
            CyclePhase::QuotingExit,
            "partial exit with rem_qty < dust and p_open >= dust MUST resume QuotingExit!"
        );
    }

    #[tokio::test]
    async fn quoting_exit_escalates_to_escaping_after_timeout() {
        let (mut engine, _handle, _sim_a, _sim_b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
        engine
            .create_task_inner(base_sim_task("t-qto", vec!["ETH"]), true)
            .unwrap();
        engine.reconcile_all().await;

        let cfg = engine.tasks.get("t-qto").unwrap().stored.config.clone();
        let now = now_ms();
        let mut cyc = CycleRecord::new("vcyc_qto_1".into(), &cfg, "ETH".into(), Side::Buy, 0.1, 60, now - 2_000_000);
        cyc.primary_entry_qty = 0.1;
        cyc.hedge_entry_qty = 0.1;
        cyc.phase = CyclePhase::QuotingExit;
        let mut ac = ActiveCycleState::new(cyc, None, now);
        // Simulate being stuck in QuotingExit past MAX_QUOTING_EXIT_SECS
        ac.exit_started_ts_ms = Some(now - ((MAX_QUOTING_EXIT_SECS + 5) as i64) * 1000);
        engine.tasks.get_mut("t-qto").unwrap().active_cycle = Some(ac);

        engine.tick_quoting_exit("t-qto", now).await;
        let ac = engine.tasks.get("t-qto").unwrap().active_cycle.as_ref().unwrap();
        assert_eq!(ac.cycle.phase, CyclePhase::Escaping);
        assert_eq!(ac.cycle.close_reason.as_deref(), Some("quoting_exit_timeout"));
    }

    #[test]
    fn telegram_prefs_filtering_respects_rules_and_master_switch() {
        let tmp = std::env::temp_dir().join(format!(
            "entropy_vol_tg_prefs_{}.json",
            std::process::id()
        ));
        std::fs::write(
            &tmp,
            r#"{"enabled":true,"rules":{"vol.halt_wear":false,"vol.halt_margin":true}}"#,
        )
        .unwrap();
        assert!(!is_telegram_rule_enabled_at(&tmp, "vol.halt_wear"));
        assert!(is_telegram_rule_enabled_at(&tmp, "vol.halt_margin"));
        assert!(is_telegram_rule_enabled_at(&tmp, "vol.halt_orphan"));
        std::fs::write(&tmp, r#"{"enabled":false,"rules":{"vol.halt_margin":true}}"#).unwrap();
        assert!(!is_telegram_rule_enabled_at(&tmp, "vol.halt_margin"));
        let _ = std::fs::remove_file(&tmp);
    }

    #[tokio::test]
    async fn m5_single_venue_mm_roundtrip_settles_cycle_and_venue_ledger() {
        let (mut engine, handle, sim_a, _sim_b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
        // Widen SimA spread slightly to 3.3bp so M5 quotes both bid and ask cleanly
        sim_a.push_bbo("ETH", 2999.5, 3000.5, 0.0);

        let mut cfg = base_sim_task("t-m5", vec!["ETH"]);
        cfg.mode = VolMode::SingleVenueMm;
        cfg.primary_venue = VenueId::SimA;
        cfg.hedge_venue = VenueId::SimA;
        cfg.count_hedge_as_target = false;
        cfg.notional_per_cycle_usd = 300.0;
        cfg.mm_max_pos_notional_usd = 900.0;
        cfg.mm_min_spread_bps = 0.5;
        cfg.mm_edge_bps = 1.0;
        cfg.mm_min_requote_ms = 500;
        cfg.mm_deadband_bps = 0.5;
        engine.create_task_inner(cfg, true).unwrap();
        engine.reconcile_all().await;

        // Tick 1: places two-sided PostOnly bid + ask on SimA
        engine.step_once_for_test().await;
        assert_eq!(
            sim_a.open_order_count(),
            2,
            "M5 must place both bid and ask resting quotes on SimA!"
        );
        let (bid_ord, ask_ord) = {
            let mm = engine
                .tasks
                .get("t-m5")
                .unwrap()
                .mm_syms
                .get("ETH")
                .unwrap();
            (
                mm.bid_order.clone().expect("bid order"),
                mm.ask_order.clone().expect("ask order"),
            )
        };
        assert!(bid_ord.price < ask_ord.price);

        // Simulate Buy fill at bid -> opens long M5 inventory & CycleRecord
        engine
            .handle_fill(FillEvent {
                venue: VenueId::SimA,
                symbol: "ETH".into(),
                trade_id: "m5_buy_1".into(),
                order_id: bid_ord.order_id.clone(),
                client_order_id: Some(bid_ord.client_order_id.clone()),
                side: Side::Buy,
                price: bid_ord.price,
                qty: bid_ord.qty,
                fee_usd: 0.0,
                is_maker: true,
                ts_ms: now_ms(),
            })
            .await;
        assert!(
            engine.tasks.get("t-m5").unwrap().mm_syms["ETH"]
                .active_cycle
                .is_some()
        );

        // Duplicate WS trade_id must be ignored idempotently!
        engine
            .handle_fill(FillEvent {
                venue: VenueId::SimA,
                symbol: "ETH".into(),
                trade_id: "m5_buy_1".into(),
                order_id: bid_ord.order_id.clone(),
                client_order_id: Some(bid_ord.client_order_id.clone()),
                side: Side::Buy,
                price: bid_ord.price,
                qty: bid_ord.qty,
                fee_usd: 0.0,
                is_maker: true,
                ts_ms: now_ms(),
            })
            .await;
        assert!(
            (engine.tasks.get("t-m5").unwrap().mm_syms["ETH"].pos.qty - bid_ord.qty).abs() < 1e-9,
            "duplicate M5 fill must not double-count inventory"
        );

        // Simulate Sell fill at ask -> closes roundtrip with positive spread capture!
        engine
            .handle_fill(FillEvent {
                venue: VenueId::SimA,
                symbol: "ETH".into(),
                trade_id: "m5_sell_1".into(),
                order_id: ask_ord.order_id.clone(),
                client_order_id: Some(ask_ord.client_order_id.clone()),
                side: Side::Sell,
                price: ask_ord.price,
                qty: bid_ord.qty,
                fee_usd: 0.0,
                is_maker: true,
                ts_ms: now_ms(),
            })
            .await;

        assert!(
            engine.tasks.get("t-m5").unwrap().mm_syms["ETH"]
                .active_cycle
                .is_none(),
            "flat M5 roundtrip must settle active_cycle"
        );
        let cycles = handle
            .store
            .load_recent_filled_cycles(Some("t-m5"), None, 10)
            .unwrap();
        assert_eq!(cycles.len(), 1);
        assert_eq!(cycles[0].phase, CyclePhase::Settled);
        assert!(cycles[0].net_pnl_usd > 0.0, "spread capture should be profitable");
        assert!(cycles[0].wear_bps < 0.0, "profitable roundtrip has negative wear");
        assert!(cycles[0].target_volume_usd > 500.0);

        let ledger = handle.store.compute_and_write_venue_ledger().unwrap();
        let sim_a_l = ledger.venues.get("sim_a").expect("sim_a ledger entry");
        assert!(sim_a_l.realized_price_pnl_usd > 0.0);
    }

    #[tokio::test]
    async fn route_c_zero_fee_hedge_gate_and_best_edge_entry() {
        // SimB has 2.8bp taker fee (like Lighter Advanced tier) -> require_zero_fee_hedge MUST block!
        let (mut engine, _handle, sim_a, sim_b, _sd) = setup_sim_engine(1.0, 0.4, 2.8).await;
        let mut cfg = base_sim_task("t-rc-gate", vec!["ETH"]);
        cfg.mode = VolMode::CrossMakerTaker;
        cfg.direction_policy = DirectionPolicy::BestEdge;
        cfg.require_zero_fee_hedge = true;
        cfg.max_entry_adverse_basis_bps = -1.5;
        engine.create_task_inner(cfg, true).unwrap();
        engine.reconcile_all().await;

        // Even with +5bp favorable edge, 2.8bp hedge taker fee MUST block entry!
        sim_a.push_bbo("ETH", 2998.0, 2998.5, 0.0);
        sim_b.push_bbo("ETH", 3000.0, 3000.5, 0.0);
        engine.step_once_for_test().await;
        assert_eq!(
            sim_a.open_order_count(),
            0,
            "require_zero_fee_hedge must block paid hedge tier"
        );
        let note = engine
            .tasks
            .get("t-rc-gate")
            .unwrap()
            .last_note
            .clone()
            .unwrap_or_default();
        assert!(
            note.contains("hedge_fee_not_zero"),
            "expected fee gate note, got: {note}"
        );

        // Now test with 0.0bp hedge taker fee + BestEdge: should pick Buy on SimA when SimB bid > SimA bid!
        let (mut engine2, _h2, sim_a2, sim_b2, _sd2) = setup_sim_engine(1.0, 0.0, 0.0).await;
        let mut cfg2 = base_sim_task("t-rc-ok", vec!["ETH"]);
        cfg2.mode = VolMode::CrossMakerTaker;
        cfg2.direction_policy = DirectionPolicy::BestEdge;
        cfg2.require_zero_fee_hedge = true;
        cfg2.max_entry_adverse_basis_bps = -1.5;
        cfg2.entry_offset_bps = 0.2;
        engine2.create_task_inner(cfg2, true).unwrap();
        engine2.reconcile_all().await;

        sim_a2.push_bbo("ETH", 2998.5, 2999.0, 0.0);
        sim_b2.push_bbo("ETH", 3000.0, 3000.5, 0.0);
        engine2.step_once_for_test().await;
        assert_eq!(
            sim_a2.open_order_count(),
            1,
            "BestEdge with +5bp edge & 0bp hedge must place entry order"
        );
        let ac = engine2
            .tasks
            .get("t-rc-ok")
            .unwrap()
            .active_cycle
            .as_ref()
            .unwrap();
        assert_eq!(ac.cycle.primary_side, Side::Buy);
    }

    #[tokio::test]
    async fn filled_cycle_summaries_not_truncated_by_unfilled_rows() {
        let (mut engine, handle, _sim_a, _sim_b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
        let cfg = base_sim_task("t-trunc", vec!["ETH"]);
        engine.create_task_inner(cfg.clone(), false).unwrap();

        let now = now_ms();
        // Insert 2 genuine filled cycles older than 260 unfilled entry-cancel cycles!
        for i in 0..2 {
            let mut c = CycleRecord::new(
                format!("real_{i}"),
                &cfg,
                "ETH".into(),
                Side::Buy,
                0.5,
                60,
                now - 500_000 + i * 1000,
            );
            c.phase = CyclePhase::Settled;
            c.settled_ts_ms = Some(now - 499_000 + i * 1000);
            c.primary_entry_qty = 0.5;
            c.primary_entry_notional = 1500.0;
            c.primary_exit_qty = 0.5;
            c.primary_exit_notional = 1499.7;
            c.recompute_attribution(None);
            handle.store.upsert_cycle(&c).unwrap();
        }
        // Insert 260 newer unfilled cycles (more than the old LIMIT 200!)
        for i in 0..260 {
            let mut c = CycleRecord::new(
                format!("empty_{i}"),
                &cfg,
                "ETH".into(),
                Side::Buy,
                0.5,
                60,
                now - 260_000 + i * 500,
            );
            c.phase = CyclePhase::Settled;
            c.settled_ts_ms = Some(now - 259_500 + i * 500);
            c.close_reason = Some("entry_requote_bbo_drift".into());
            handle.store.upsert_cycle(&c).unwrap();
        }

        engine.refresh_task_stats();
        let tr = engine.tasks.get("t-trunc").unwrap();
        assert!(
            tr.today_target_vol_usd > 5900.0,
            "today_target_vol_usd must not be drowned by 260 unfilled rows, got {}",
            tr.today_target_vol_usd
        );
        let (_, all_sum) = engine.compute_summaries();
        assert_eq!(all_sum.completed_cycles, 2);
        assert!(all_sum.target_volume_usd > 5900.0);
    }

    #[tokio::test]
    async fn m5_issue04_stop_cancels_orders_reliably_across_modes_cancel_errors_and_fills() {
        let make_m5_cfg = |id: &str| {
            let mut cfg = base_sim_task(id, vec!["ETH"]);
            cfg.mode = VolMode::SingleVenueMm;
            cfg.primary_venue = VenueId::SimA;
            cfg.hedge_venue = VenueId::SimA;
            cfg.count_hedge_as_target = false;
            cfg.notional_per_cycle_usd = 300.0;
            cfg.mm_max_pos_notional_usd = 900.0;
            cfg.mm_min_spread_bps = 0.5;
            cfg.mm_edge_bps = 1.0;
            cfg.mm_min_requote_ms = 500;
            cfg.mm_deadband_bps = 0.5;
            cfg
        };

        // 1. Normal stop (`flatten=false`): MUST cancel both resting quotes before becoming Stopped!
        {
            let (mut engine, _h, sim_a, _sim_b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
            sim_a.push_bbo("ETH", 2999.5, 3000.5, 0.0);
            engine.create_task_inner(make_m5_cfg("t-m5-nof"), true).unwrap();
            engine.reconcile_all().await;
            engine.step_once_for_test().await;
            assert_eq!(sim_a.open_order_count(), 2);

            let v = engine
                .stop_task_inner("t-m5-nof", false, "normal_stop".into())
                .await
                .unwrap();
            assert_eq!(v.status, TaskStatus::Stopped);
            assert_eq!(
                sim_a.open_order_count(),
                0,
                "normal stop (flatten=false) must cancel ALL resting M5 quotes!"
            );
        }

        // 2. Flatten stop (`flatten=true`) with cancel failure/timeout:
        //    MUST stay Stopping & retain tracking until cancel succeeds!
        {
            let (mut engine, _h, sim_a, _sim_b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
            sim_a.push_bbo("ETH", 2999.5, 3000.5, 0.0);
            engine.create_task_inner(make_m5_cfg("t-m5-err"), true).unwrap();
            engine.reconcile_all().await;
            engine.step_once_for_test().await;
            assert_eq!(sim_a.open_order_count(), 2);

            sim_a.set_fail_cancels(true);
            let v1 = engine
                .stop_task_inner("t-m5-err", true, "stop_cancel_fail".into())
                .await
                .unwrap();
            assert_eq!(
                v1.status,
                TaskStatus::Stopping,
                "must NOT become Stopped while cancel failed and 2 quotes still rest!"
            );
            assert_eq!(sim_a.open_order_count(), 2);
            engine.step_once_for_test().await;
            assert_eq!(
                engine.tasks.get("t-m5-err").unwrap().stored.status,
                TaskStatus::Stopping
            );

            // Recover cancel -> next tick cancels all quotes & transitions cleanly to Stopped!
            sim_a.set_fail_cancels(false);
            engine.step_once_for_test().await;
            assert_eq!(sim_a.open_order_count(), 0);
            assert_eq!(
                engine.tasks.get("t-m5-err").unwrap().stored.status,
                TaskStatus::Stopped
            );
        }

        // 3. Fill arriving during failed cancel (`flatten=true`):
        //    Engine must ingest the fill, cancel the opposite quote, IOC-flatten inventory to 0, and only then stop!
        {
            let (mut engine, _h, sim_a, _sim_b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
            sim_a.push_bbo("ETH", 2999.5, 3000.5, 0.0);
            engine.create_task_inner(make_m5_cfg("t-m5-fill"), true).unwrap();
            engine.reconcile_all().await;
            engine.step_once_for_test().await;
            assert_eq!(sim_a.open_order_count(), 2);

            let bid_ord = engine.tasks.get("t-m5-fill").unwrap().mm_syms["ETH"]
                .bid_order
                .clone()
                .expect("bid order");

            sim_a.set_fail_cancels(true);
            engine
                .stop_task_inner("t-m5-fill", true, "stop_during_fill".into())
                .await
                .unwrap();
            assert_eq!(
                engine.tasks.get("t-m5-fill").unwrap().stored.status,
                TaskStatus::Stopping
            );

            // Resting bid fills on exchange while cancel was failing!
            // `sim_a.push_bbo` matches bid_ord and pushes the real Fill event into engine's event_rx.
            sim_a.push_bbo("ETH", bid_ord.price - 0.05, bid_ord.price + 0.10, 0.0);
            assert_eq!(sim_a.open_order_count(), 1, "ask order still resting on exchange");

            // Step 1 (cancels still failing): ingests fill, tries canceling ask (fails -> stays Stopping),
            // and immediately sends reduce-only IOC to flatten the filled long on SimA!
            engine.step_once_for_test().await;
            assert_eq!(
                engine.tasks.get("t-m5-fill").unwrap().stored.status,
                TaskStatus::Stopping,
                "must stay Stopping while ask order cancel is still failing"
            );
            let acct = sim_a.fetch_account_snapshot().await.unwrap();
            let eth_pos = acct
                .positions
                .iter()
                .find(|p| p.symbol == "ETH")
                .map(|p| p.qty.abs())
                .unwrap_or(0.0);
            assert!(
                eth_pos < 1e-6,
                "flatten=true must IOC-flatten fill received during cancel, remaining={eth_pos}"
            );

            // Step 2 (cancels recover): processes IOC fill, cancels remaining ask -> transitions to Stopped!
            sim_a.set_fail_cancels(false);
            engine.step_once_for_test().await;
            assert_eq!(sim_a.open_order_count(), 0);
            assert_eq!(
                engine.tasks.get("t-m5-fill").unwrap().stored.status,
                TaskStatus::Stopped
            );
        }
    }

    #[tokio::test]
    async fn m5_issue04_restart_restores_orders_and_intent_and_queued_fill_flattens() {
        let make_m5_cfg = |id: &str, sym: &str| {
            let mut cfg = base_sim_task(id, vec![sym]);
            cfg.mode = VolMode::SingleVenueMm;
            cfg.primary_venue = VenueId::SimA;
            cfg.hedge_venue = VenueId::SimA;
            cfg.count_hedge_as_target = false;
            cfg.notional_per_cycle_usd = 300.0;
            cfg.mm_max_pos_notional_usd = 900.0;
            cfg.mm_min_spread_bps = 0.5;
            cfg.mm_edge_bps = 1.0;
            cfg.mm_min_requote_ms = 500;
            cfg.mm_deadband_bps = 0.5;
            cfg
        };

        // 04a: Restart while Stopping (flatten=false) restores tracked orders, preserves stop_flatten=false,
        //      cancels ONLY this task's orders, and keeps another task's resting orders intact!
        {
            let (mut engine, _h, sim_a, _sim_b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
            sim_a.push_bbo("ETH", 2999.5, 3000.5, 0.0);
            sim_a.push_bbo("SOL", 179.95, 180.05, 0.0);
            engine.create_task_inner(make_m5_cfg("t-m5-nof", "ETH"), true).unwrap();
            engine.create_task_inner(make_m5_cfg("t-m5-keep", "SOL"), true).unwrap();
            engine.reconcile_all().await;
            engine.step_once_for_test().await;
            assert_eq!(sim_a.open_order_count(), 4);

            sim_a.set_fail_cancels(true);
            let stopped = engine
                .stop_task_inner("t-m5-nof", false, "stop".into())
                .await
                .unwrap();
            assert_eq!(stopped.status, TaskStatus::Stopping);
            sim_a.set_fail_cancels(false);

            let (mut reboot, _h2) = VolEngine::new(
                engine.venues.clone(),
                None,
                engine.specs.clone(),
                engine.bbos.clone(),
                engine.store.clone(),
                engine.risk.clone(),
                true,
                15,
                Some(42),
            )
            .unwrap();
            reboot.reconcile_all().await;
            reboot.step_once_for_test().await;

            let t = &reboot.tasks["t-m5-nof"];
            assert!(!t.stop_flatten, "restart must preserve original flatten=false intent!");
            assert_eq!(t.stored.status, TaskStatus::Stopped);
            let eth_orders = sim_a.fetch_open_orders(Some("ETH")).await.unwrap();
            let sol_orders = sim_a.fetch_open_orders(Some("SOL")).await.unwrap();
            assert_eq!(eth_orders.len(), 0, "stopped task's ETH quotes must be canceled after restart");
            assert_eq!(sol_orders.len(), 2, "other running task's SOL quotes must be preserved");
        }

        // 04b: Queued fill not yet consumed when stop(flatten=true) is called -> must NOT stop with live position!
        {
            let (mut engine, _h, sim_a, _sim_b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
            sim_a.push_bbo("ETH", 2999.5, 3000.5, 0.0);
            engine.create_task_inner(make_m5_cfg("t-m5-qf", "ETH"), true).unwrap();
            engine.reconcile_all().await;
            engine.step_once_for_test().await;
            assert_eq!(sim_a.open_order_count(), 2);

            let px = engine.tasks["t-m5-qf"].mm_syms["ETH"]
                .bid_order
                .as_ref()
                .unwrap()
                .price;
            sim_a.push_bbo("ETH", px - 0.05, px + 0.10, 0.0);
            assert_eq!(sim_a.open_order_count(), 1);

            let _ = engine
                .stop_task_inner("t-m5-qf", true, "stop".into())
                .await
                .unwrap();
            for _ in 0..3 {
                engine.step_once_for_test().await;
            }
            let t = &engine.tasks["t-m5-qf"];
            let qty = sim_a
                .fetch_account_snapshot()
                .await
                .unwrap()
                .positions
                .iter()
                .find(|p| p.symbol == "ETH")
                .map(|p| p.qty)
                .unwrap_or(0.0);
            assert_eq!(t.stored.status, TaskStatus::Stopped);
            assert!(qty.abs() < 1e-6, "exchange ETH pos must be flat, got {qty}");
            assert!(t.mm_syms["ETH"].pos.qty.abs() < 1e-6);
            assert_eq!(sim_a.open_order_count(), 0);
        }
    }

    #[tokio::test]
    async fn m5_issue04cd_foreign_position_preserved_and_restart_reconciles_unconsumed_fill() {
        let make_m5_cfg = |id: &str| {
            let mut cfg = base_sim_task(id, vec!["ETH"]);
            cfg.mode = VolMode::SingleVenueMm;
            cfg.primary_venue = VenueId::SimA;
            cfg.hedge_venue = VenueId::SimA;
            cfg.count_hedge_as_target = false;
            cfg.mm_max_pos_notional_usd = 900.0;
            cfg.mm_min_spread_bps = 0.5;
            cfg.mm_edge_bps = 1.0;
            cfg.mm_min_requote_ms = 500;
            cfg.mm_deadband_bps = 0.5;
            cfg
        };

        // 04c: External strategy increases shared-account ETH position 0.1 -> 0.3 between reconciliations
        //      while M5 never placed orders or had fills -> MUST emit 0 exit orders and leave 0.3 ETH intact!
        for refresh in [true, false] {
            let (mut engine, _handle, sim, _other, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
            sim.push_bbo("ETH", 2999.5, 3000.5, 0.0);
            sim.inject_foreign_position("ETH", 0.1);
            engine.create_task_inner(make_m5_cfg("m5-ext"), true).unwrap();
            engine.reconcile_all().await;
            engine.step_once_for_test().await;
            assert_eq!(sim.open_order_count(), 0);
            assert_eq!(engine.guard.foreign_pos_qty(VenueId::SimA, "ETH"), 0.1);
            assert!(engine.owned_orders_by_id.is_empty());

            sim.inject_foreign_position("ETH", 0.3);
            if refresh {
                engine.reconcile_all().await;
            }
            engine
                .stop_task_inner("m5-ext", true, "stop".into())
                .await
                .unwrap();
            engine.step_once_for_test().await;

            let qty = sim
                .fetch_account_snapshot()
                .await
                .unwrap()
                .positions
                .iter()
                .find(|p| p.symbol == "ETH")
                .map(|p| p.qty)
                .unwrap_or_default();
            let exits = engine
                .owned_orders_by_id
                .values()
                .filter(|o| o.is_exit)
                .count();
            assert_eq!(exits, 0, "04c refresh={refresh}: must emit 0 exit orders");
            assert!(
                (qty - 0.3).abs() < 1e-6,
                "04c refresh={refresh}: external 0.3 ETH must remain untouched, got {qty}"
            );
        }

        // 04d (part 1): Buy order fills 0.1 ETH, stop(flatten=true) runs, engine restarts BEFORE consuming
        //               queued WS fills -> reboot reconciles fills via fetch_order_fills, finishes flattening
        //               to 0.0 ETH with 0.0 foreign, and transitions cleanly to Stopped!
        {
            let (mut engine, _handle, sim, _other, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
            sim.push_bbo("ETH", 2999.5, 3000.5, 0.0);
            engine.create_task_inner(make_m5_cfg("m5-ext"), true).unwrap();
            engine.reconcile_all().await;
            engine.step_once_for_test().await;
            assert_eq!(sim.open_order_count(), 2);

            let px = engine.tasks["m5-ext"].mm_syms["ETH"]
                .bid_order
                .as_ref()
                .unwrap()
                .price;
            sim.push_bbo("ETH", px - 0.05, px + 0.10, 0.0);
            assert_eq!(sim.open_order_count(), 1);
            engine
                .stop_task_inner("m5-ext", true, "stop".into())
                .await
                .unwrap();
            assert_eq!(engine.tasks["m5-ext"].stored.status, TaskStatus::Stopping);

            let (mut reboot, _handle2) = VolEngine::new(
                engine.venues.clone(),
                None,
                engine.specs.clone(),
                engine.bbos.clone(),
                engine.store.clone(),
                engine.risk.clone(),
                true,
                15,
                Some(42),
            )
            .unwrap();
            drop(engine);
            let (_tx, rx) = watch::channel(false);
            let v = sim.clone();
            let events = reboot.event_sender();
            tokio::spawn(async move { v.start_streams(vec!["ETH".into()], events, rx).await });
            tokio::time::sleep(Duration::from_millis(20)).await;
            reboot.reconcile_all().await;
            for _ in 0..3 {
                reboot.step_once_for_test().await;
            }
            let task = &reboot.tasks["m5-ext"];
            let qty = sim
                .fetch_account_snapshot()
                .await
                .unwrap()
                .positions
                .iter()
                .find(|p| p.symbol == "ETH")
                .map(|p| p.qty)
                .unwrap_or_default();
            let foreign = reboot.guard.foreign_pos_qty(VenueId::SimA, "ETH");
            assert!(task.stop_flatten);
            assert!(qty.abs() < 1e-6, "04d: ETH must be flat after reboot, got {qty}");
            assert!(foreign.abs() < 1e-6, "04d: foreign must be 0, got {foreign}");
            assert_eq!(task.stored.status, TaskStatus::Stopped);
        }

        // 04d (part 2): Fill lookup fails during stop_task_inner AND process restarts before consuming
        //               the 0.1 ETH buy fill -> reboot MUST keep ownership, NOT classify 0.1 ETH as foreign
        //               once lookup recovers, and flatten cleanly to 0.0 ETH!
        //               And if venue does NOT support fill lookup (`Ok(None)`), MUST stay Stopping!
        {
            let (mut engine, _handle, sim, _other, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
            sim.push_bbo("ETH", 2999.5, 3000.5, 0.0);
            engine.create_task_inner(make_m5_cfg("m5-unconf"), true).unwrap();
            engine.reconcile_all().await;
            engine.step_once_for_test().await;
            assert_eq!(sim.open_order_count(), 2);

            let px = engine.tasks["m5-unconf"].mm_syms["ETH"]
                .bid_order
                .as_ref()
                .unwrap()
                .price;
            sim.push_bbo("ETH", px - 0.05, px + 0.10, 0.0);
            assert_eq!(sim.open_order_count(), 1);

            // Lose the entire private stream as well as the lookup during stop & initial reboot.
            let _lost_stream = engine.event_rx.take();
            sim.set_unsupported_order_fills(true);
            engine
                .stop_task_inner("m5-unconf", true, "stop".into())
                .await
                .unwrap();
            assert_eq!(engine.tasks["m5-unconf"].stored.status, TaskStatus::Stopping);

            let (mut reboot, _handle2) = VolEngine::new(
                engine.venues.clone(),
                None,
                engine.specs.clone(),
                engine.bbos.clone(),
                engine.store.clone(),
                engine.risk.clone(),
                true,
                15,
                Some(42),
            )
            .unwrap();
            drop(engine);
            let (_tx, rx) = watch::channel(false);
            let v = sim.clone();
            let events = reboot.event_sender();
            tokio::spawn(async move { v.start_streams(vec!["ETH".into()], events, rx).await });
            tokio::time::sleep(Duration::from_millis(20)).await;

            // While venue cannot confirm fills -> MUST remain Stopping (never Stopped with 0.1 ETH!)
            reboot.reconcile_all().await;
            reboot.step_once_for_test().await;
            assert_eq!(
                reboot.tasks["m5-unconf"].stored.status,
                TaskStatus::Stopping,
                "unconfirmable order fills must keep task Stopping"
            );
            assert!(
                !reboot.tasks["m5-unconf"].mm_syms["ETH"]
                    .pending_confirm_orders
                    .is_empty()
            );

            // Once fill query recovers -> reboot reconciles 0.1 ETH buy fill as M5-owned (NOT foreign!),
            // flattens it to 0.0 ETH, and stops cleanly!
            sim.set_unsupported_order_fills(false);
            reboot.reconcile_all().await;
            assert!(
                reboot.guard.foreign_pos_qty(VenueId::SimA, "ETH").abs() < 1e-6,
                "reconciled M5 fill must NOT be classified as foreign!"
            );
            for _ in 0..3 {
                reboot.step_once_for_test().await;
            }
            let qty = sim
                .fetch_account_snapshot()
                .await
                .unwrap()
                .positions
                .iter()
                .find(|p| p.symbol == "ETH")
                .map(|p| p.qty)
                .unwrap_or_default();
            assert!(qty.abs() < 1e-6, "recovered reboot must flatten ETH to 0, got {qty}");
            assert_eq!(reboot.tasks["m5-unconf"].stored.status, TaskStatus::Stopped);
        }
    }

    #[tokio::test]
    async fn m5_issue04efg_delayed_ioc_zero_fill_cancel_live_gate_and_manual_resolve() {
        let make_cfg = |id: &str| {
            let mut cfg = base_sim_task(id, vec!["ETH"]);
            cfg.mode = VolMode::SingleVenueMm;
            cfg.primary_venue = VenueId::SimA;
            cfg.hedge_venue = VenueId::SimA;
            cfg.count_hedge_as_target = false;
            cfg.mm_max_pos_notional_usd = 900.0;
            cfg.mm_min_spread_bps = 0.5;
            cfg.mm_edge_bps = 1.0;
            cfg.mm_min_requote_ms = 500;
            cfg.mm_deadband_bps = 0.5;
            cfg
        };

        // 04e: Delayed WS fill confirmation across IOC retry interval MUST NOT send a second flatten
        //      that eats into external 0.3 ETH shared-account position (both with & without fill lookup)!
        for unsupported in [false, true] {
            let (mut e, _h, sim, _b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
            sim.set_unsupported_order_fills(unsupported);
            sim.push_bbo("ETH", 2999.5, 3000.5, 0.0);
            let cfg = make_cfg("m5-04e");
            e.create_task_inner(cfg.clone(), true).unwrap();
            e.reconcile_all().await;
            e.step_once_for_test().await;
            let px = e.tasks["m5-04e"].mm_syms["ETH"].bid_order.as_ref().unwrap().price;
            sim.push_bbo("ETH", px - 0.05, px + 0.10, 0.0);
            e.step_once_for_test().await;
            assert!((e.tasks["m5-04e"].mm_syms["ETH"].pos.qty - 0.1).abs() < 1e-6);

            sim.inject_foreign_position("ETH", 0.3);
            e.sim_mode = false;
            let _delayed = e.event_rx.take();
            e.stop_task_inner("m5-04e", true, "stop".into()).await.unwrap();
            let first = sim
                .fetch_account_snapshot()
                .await
                .unwrap()
                .positions
                .iter()
                .find(|p| p.symbol == "ETH")
                .map(|p| p.qty)
                .unwrap_or_default();
            assert!((first - 0.3).abs() < 1e-6);
            e.tick_mm_flatten_all("m5-04e", &cfg, now_ms() + 3_000).await;
            let second = sim
                .fetch_account_snapshot()
                .await
                .unwrap()
                .positions
                .iter()
                .find(|p| p.symbol == "ETH")
                .map(|p| p.qty)
                .unwrap_or_default();
            assert!(
                (second - 0.3).abs() < 1e-6,
                "04e unsupported={unsupported}: retry must NOT double-flatten external ETH, got {second}"
            );
        }

        // 04g (part 1): Zero-fill cancel during normal stop(flatten=false) resolves cleanly via OrderClosed
        //               even when REST per-order fill lookup is unsupported!
        for unsupported in [false, true] {
            let (mut e, _h, sim, _b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
            sim.set_unsupported_order_fills(unsupported);
            sim.push_bbo("ETH", 2999.5, 3000.5, 0.0);
            e.create_task_inner(make_cfg("m5-04g-stop"), true).unwrap();
            e.reconcile_all().await;
            e.step_once_for_test().await;
            assert_eq!(sim.open_order_count(), 2);
            e.sim_mode = false;
            e.stop_task_inner("m5-04g-stop", false, "stop".into())
                .await
                .unwrap();
            for _ in 0..3 {
                e.reconcile_all().await;
                e.step_once_for_test().await;
            }
            assert_eq!(sim.open_order_count(), 0);
            assert_eq!(
                e.tasks["m5-04g-stop"].stored.status,
                TaskStatus::Stopped,
                "04g unsupported={unsupported}: normal stop must complete"
            );
            assert!(e.tasks["m5-04g-stop"].mm_syms["ETH"]
                .pending_confirm_orders
                .is_empty());
        }

        // 04g (part 2): Zero-fill cancel during repricing resolves via OrderClosed and replaces both quotes!
        for unsupported in [false, true] {
            let (mut e, _h, sim, _b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
            sim.set_unsupported_order_fills(unsupported);
            sim.set_block_maker_fills(true);
            sim.push_bbo("ETH", 2999.5, 3000.5, 0.0);
            e.create_task_inner(make_cfg("m5-04g-reprice"), true).unwrap();
            e.reconcile_all().await;
            e.step_once_for_test().await;
            assert_eq!(sim.open_order_count(), 2);
            e.sim_mode = false;
            tokio::time::sleep(Duration::from_millis(600)).await;
            sim.push_bbo("ETH", 3000.5, 3001.5, 0.0);
            e.step_once_for_test().await;
            for _ in 0..5 {
                tokio::time::sleep(Duration::from_millis(120)).await;
                e.reconcile_all().await;
                e.step_once_for_test().await;
            }
            assert_eq!(
                sim.open_order_count(),
                2,
                "04g unsupported={unsupported}: repricing must re-quote 2 orders"
            );
        }

        // 04f: Live capability gate refuses starting M5 on unsupported venue; AND manual resolve API
        //      allows operator to settle an unconfirmable restart order without guessing from net pos!
        {
            let (mut e, _h, sim, _b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
            sim.set_unsupported_order_fills(true);
            e.sim_mode = false;
            assert!(
                e.create_task_inner(make_cfg("m5-live-gate"), true).is_err(),
                "live M5 must refuse to start on venue without authoritative order fill lookup"
            );
            // Creating paused is allowed for config inspection, but starting must be refused
            e.create_task_inner(make_cfg("m5-live-gate"), false).unwrap();
            assert!(e
                .set_task_status("m5-live-gate", TaskStatus::Running, None)
                .is_err());

            // Manual resolve completes an unconfirmable restart fill and flattens cleanly
            sim.set_unsupported_order_fills(false);
            e.sim_mode = true;
            sim.push_bbo("ETH", 2999.5, 3000.5, 0.0);
            e.create_task_inner(make_cfg("m5-manual"), true).unwrap();
            e.reconcile_all().await;
            e.step_once_for_test().await;
            let bid = e.tasks["m5-manual"].mm_syms["ETH"]
                .bid_order
                .clone()
                .unwrap();
            sim.push_bbo("ETH", bid.price - 0.05, bid.price + 0.10, 0.0);
            let _lost_stream = e.event_rx.take(); // No queued WS evidence for manual recovery.
            sim.set_unsupported_order_fills(true);
            e.stop_task_inner("m5-manual", true, "stop".into())
                .await
                .unwrap();

            let (mut reboot, _h2) = VolEngine::new(
                e.venues.clone(),
                None,
                e.specs.clone(),
                e.bbos.clone(),
                e.store.clone(),
                e.risk.clone(),
                false,
                15,
                Some(42),
            )
            .unwrap();
            drop(e);
            let (_tx, rx) = watch::channel(false);
            let v = sim.clone();
            let ev_tx = reboot.event_sender();
            tokio::spawn(async move { v.start_streams(vec!["ETH".into()], ev_tx, rx).await });
            tokio::time::sleep(Duration::from_millis(20)).await;
            reboot.reconcile_all().await;
            reboot.step_once_for_test().await;
            assert_eq!(reboot.tasks["m5-manual"].stored.status, TaskStatus::Stopping);
            let view = VolEngine::make_task_view(&reboot.tasks["m5-manual"], now_ms());
            assert_eq!(view.pending_confirm_orders.len(), 2);

            // Operator resolves verified fills (bid filled 0.1 ETH, ask canceled with 0.0) ->
            // engine books 0.1 ETH long, flattens to 0.0 via IOC, and transitions cleanly to Stopped!
            for pend in &view.pending_confirm_orders {
                let (fq, px) = if pend.order_id == bid.order_id {
                    (0.1, bid.price)
                } else {
                    (0.0, 0.0)
                };
                reboot
                    .resolve_pending_order_inner("m5-manual", pend.venue, &pend.order_id, fq, px)
                    .await
                    .unwrap();
            }
            for _ in 0..3 {
                reboot.step_once_for_test().await;
            }
            let qty = sim
                .fetch_account_snapshot()
                .await
                .unwrap()
                .positions
                .iter()
                .find(|p| p.symbol == "ETH")
                .map(|p| p.qty)
                .unwrap_or_default();
            assert!(qty.abs() < 1e-6, "manual resolve must flatten 0.1 ETH -> 0, got {qty}");
            assert_eq!(reboot.tasks["m5-manual"].stored.status, TaskStatus::Stopped);
        }
    }

    fn mm_recovery_config(id: &str) -> VolTaskConfig {
        let mut cfg = base_sim_task(id, vec!["ETH"]);
        cfg.mode = VolMode::SingleVenueMm;
        cfg.primary_venue = VenueId::SimA;
        cfg.hedge_venue = VenueId::SimA;
        cfg.count_hedge_as_target = false;
        cfg.mm_max_pos_notional_usd = 900.0;
        cfg.mm_min_spread_bps = 0.5;
        cfg.mm_edge_bps = 1.0;
        cfg.mm_min_requote_ms = 500;
        cfg.mm_deadband_bps = 0.5;
        cfg
    }

    #[tokio::test]
    async fn m5_stop_flushes_queued_reports_before_restart_without_lookup() {
        let (mut e, _h, sim, _b, sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
        sim.push_bbo("ETH", 2999.5, 3000.5, 0.0);
        e.create_task_inner(mm_recovery_config("queued"), true).unwrap();
        e.reconcile_all().await;
        e.step_once_for_test().await;
        let bid = e.tasks["queued"].mm_syms["ETH"].bid_order.clone().unwrap();
        e.start_event_demux(sd.subscribe());
        sim.set_unsupported_order_fills(true);
        sim.inject_foreign_position("ETH", 0.3);
        sim.push_bbo("ETH", bid.price - 0.05, bid.price + 0.10, 0.0);
        e.sim_mode = false;
        e.stop_task_inner("queued", true, "stop".into()).await.unwrap();
        let (mut reboot, _h2) = VolEngine::new(
            e.venues.clone(), None, e.specs.clone(), e.bbos.clone(), e.store.clone(),
            e.risk.clone(), false, 15, Some(42),
        ).unwrap();
        drop(e);
        let mm = &reboot.tasks["queued"].mm_syms["ETH"];
        assert!((mm.pos.qty - bid.qty).abs() < 1e-6);
        assert!(mm.pending_confirm_orders.is_empty());
        let venue = sim.clone();
        let events = reboot.event_sender();
        let rx = sd.subscribe();
        tokio::spawn(async move { venue.start_streams(vec!["ETH".into()], events, rx).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        for _ in 0..4 {
            reboot.reconcile_all().await;
            reboot.step_once_for_test().await;
        }
        assert_eq!(reboot.tasks["queued"].stored.status, TaskStatus::Stopped);
        let account = sim.fetch_account_snapshot().await.unwrap();
        let eth = account.positions.iter().find(|p| p.symbol == "ETH").unwrap();
        assert!((eth.qty - 0.3).abs() < 1e-6);
    }

    async fn late_fill_after_manual_booking(
        client_id_only: bool,
        maker_bps: f64,
        restart: bool,
    ) -> (f64, f64, f64) {
        let (mut e, _h, sim, _b, _sd) = setup_sim_engine(maker_bps, 0.0, 0.0).await;
        sim.push_bbo("ETH", 2999.5, 3000.5, 0.0);
        let cfg = mm_recovery_config("manual");
        e.sim_mode = false;
        e.create_task_inner(cfg, true).unwrap();
        e.reconcile_all().await;
        e.step_once_for_test().await;
        let bid = e.tasks["manual"].mm_syms["ETH"].bid_order.clone().unwrap();
        assert!((bid.qty - 0.1).abs() < 1e-6);
        sim.inject_foreign_position("ETH", 0.3);
        sim.push_bbo("ETH", bid.price - 0.05, bid.price + 0.10, 0.0);
        let mut late = None;
        while let Ok(ev) = e.event_rx.as_mut().unwrap().try_recv() {
            if let VenueEvent::Fill(f) = ev {
                late = Some(f);
            } else {
                e.handle_event(ev).await;
            }
        }
        let mut fill = late.unwrap();
        assert_eq!(fill.order_id, bid.order_id);
        assert_eq!(fill.client_order_id.as_deref(), Some(bid.client_order_id.as_str()));
        let expected_fee = fill.fee_usd;
        sim.set_fail_order_fills(true);
        e.stop_task_inner("manual", true, "stop".into()).await.unwrap();
        let pending = e.tasks["manual"].mm_syms["ETH"].pending_confirm_orders.clone();
        assert!(pending.iter().any(|ord| ord.order_id == bid.order_id));
        for ord in pending {
            let qty = if ord.order_id == bid.order_id { bid.qty } else { 0.0 };
            e.resolve_pending_order_inner("manual", ord.venue, &ord.order_id, qty, ord.price)
                .await.unwrap();
        }
        assert!((e.tasks["manual"].mm_syms["ETH"].pos.qty - bid.qty).abs() < 1e-6);
        sim.set_fail_order_fills(false);
        if client_id_only {
            fill.order_id.clear();
        }
        if restart {
            // Finish closing, then clear all in-memory ownership by rebuilding the engine.
            for _ in 0..4 {
                e.step_once_for_test().await;
            }
            assert_eq!(e.tasks["manual"].stored.status, TaskStatus::Stopped);
            let (reboot, _handle) = VolEngine::new(
                e.venues.clone(), None, e.specs.clone(), e.bbos.clone(), e.store.clone(),
                e.risk.clone(), true, 15, Some(42),
            ).unwrap();
            e = reboot;
        }
        if restart {
            // Real private streams can deliver one provisional fill as multiple trades.
            let mut part = fill.clone();
            part.trade_id.push_str("-part");
            part.qty *= 0.4;
            part.fee_usd *= 0.4;
            fill.qty -= part.qty;
            fill.fee_usd -= part.fee_usd;
            e.handle_event(VenueEvent::Fill(part.clone())).await;
            e.handle_event(VenueEvent::Fill(part)).await;
        }
        e.handle_event(VenueEvent::Fill(fill.clone())).await;
        e.handle_event(VenueEvent::Fill(fill)).await;
        let booked = e.tasks["manual"].mm_syms.get("ETH").map_or(0.0, |mm| mm.pos.qty);
        assert!((booked - if restart { 0.0 } else { bid.qty }).abs() < 1e-6);
        for _ in 0..4 {
            e.step_once_for_test().await;
        }
        let net = sim.fetch_account_snapshot().await.unwrap().positions.iter()
            .find(|p| p.symbol == "ETH").map(|p| p.qty).unwrap_or_default();
        let buy_fee: f64 = e.store.list_recent_fills(50).unwrap().iter()
            .filter(|row| row["side"] == "buy")
            .map(|row| row["fee_usd"].as_f64().unwrap()).sum();
        let cycles = e.store.load_all_cycles().unwrap();
        assert_eq!(cycles.len(), 1);
        let total_fee: f64 = e.store.list_recent_fills(50).unwrap().iter()
            .map(|row| row["fee_usd"].as_f64().unwrap()).sum();
        assert!((cycles[0].primary_fee_usd - total_fee).abs() < 1e-9);
        assert!((cycles[0].gross_spread_pnl_usd - total_fee - cycles[0].net_pnl_usd).abs() < 1e-9);
        (net, buy_fee, expected_fee)
    }

    #[tokio::test]
    async fn m5_manual_fee_after_settlement_and_restart() {
        let (net, fee, actual) = late_fill_after_manual_booking(true, 1.0, true).await;
        assert!((net - 0.3).abs() < 1e-6);
        assert!(actual > 0.0);
        assert!((fee - actual).abs() < 1e-9);
    }

    #[tokio::test]
    async fn m5_manual_full_id_control() {
        let (net, _, _) = late_fill_after_manual_booking(false, 0.0, false).await;
        assert!((net - 0.3).abs() < 1e-6);
    }

    #[tokio::test]
    async fn m5_manual_client_id_only() {
        let (net, _, _) = late_fill_after_manual_booking(true, 0.0, false).await;
        assert!((net - 0.3).abs() < 1e-6);
    }

    #[tokio::test]
    async fn m5_manual_then_real_fee() {
        let (net, fee, actual) = late_fill_after_manual_booking(false, 1.0, false).await;
        assert!((net - 0.3).abs() < 1e-6);
        assert!(actual > 0.0);
        assert!((fee - actual).abs() < 1e-9);
    }

    #[tokio::test]
    async fn m5_issue04hij_watermark_dedups_late_ws_update_gate_blocks_venue_switch_and_bounds_manual_qty() {
        let make_cfg = |venue: VenueId| {
            let mut cfg = base_sim_task("m5-hij", vec!["ETH"]);
            cfg.mode = VolMode::SingleVenueMm;
            cfg.primary_venue = venue;
            cfg.hedge_venue = venue;
            cfg.count_hedge_as_target = false;
            cfg.mm_max_pos_notional_usd = 900.0;
            cfg.mm_min_spread_bps = 0.5;
            cfg.mm_edge_bps = 1.0;
            cfg.mm_min_requote_ms = 500;
            cfg.mm_deadband_bps = 0.5;
            cfg
        };

        // 04i: Running task cannot update venue to unsupported venue; config and DB stay unchanged
        {
            let (mut e, _h, a, b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
            e.sim_mode = false;
            b.set_unsupported_order_fills(true);
            a.push_bbo("ETH", 2999.5, 3000.5, 0.0);
            b.push_bbo("ETH", 2999.5, 3000.5, 0.0);
            assert!(e.create_task_inner(make_cfg(VenueId::SimB), true).is_err());
            e.create_task_inner(make_cfg(VenueId::SimA), true).unwrap();
            assert!(
                e.update_task_inner("m5-hij", make_cfg(VenueId::SimB)).is_err(),
                "04i: updating Running M5 task to unsupported venue must fail"
            );
            assert_eq!(e.tasks["m5-hij"].stored.config.primary_venue, VenueId::SimA);
            e.reconcile_all().await;
            e.step_once_for_test().await;
            assert_eq!(b.open_order_count(), 0);
            // Also verify switching venue while resting orders exist is refused even for supported venue
            b.set_unsupported_order_fills(false);
            assert!(e.update_task_inner("m5-hij", make_cfg(VenueId::SimB)).is_err());
        }

        // 04j: Manual resolve rejects filled_qty > orig_order_qty (and < already_recorded), keeping pending intact
        {
            let (mut e, _h, sim, _b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
            sim.push_bbo("ETH", 2999.5, 3000.5, 0.0);
            e.create_task_inner(make_cfg(VenueId::SimA), true).unwrap();
            e.reconcile_all().await;
            e.step_once_for_test().await;
            let bid = e.tasks["m5-hij"].mm_syms["ETH"].bid_order.clone().unwrap();
            sim.set_fail_order_fills(true);
            let _lost_stream = e.event_rx.take(); // Withhold the authoritative zero-fill cancel.
            e.stop_task_inner("m5-hij", false, "stop".into()).await.unwrap();
            let res = e
                .resolve_pending_order_inner("m5-hij", bid.venue, &bid.order_id, bid.qty * 2.0, bid.price)
                .await;
            assert!(res.is_err(), "04j: filled_qty > orig_order_qty must be rejected");
            assert!(e.tasks["m5-hij"].mm_syms["ETH"].pos.qty.abs() < 1e-6);
            assert!(
                e.tasks["m5-hij"].mm_syms["ETH"]
                    .pending_confirm_orders
                    .iter()
                    .any(|o| o.order_id == bid.order_id),
                "04j: rejected manual input must keep pending order intact"
            );
        }

        // 04h: Delayed real WS fill arriving AFTER manual synthetic resolve MUST be absorbed by persistent
        //      per-order watermark -> only 0.1 ETH flattened, external 0.3 ETH preserved!
        {
            let (mut e, _h, sim, _b, _sd) = setup_sim_engine(0.0, 0.0, 0.0).await;
            sim.push_bbo("ETH", 2999.5, 3000.5, 0.0);
            e.sim_mode = false;
            e.create_task_inner(make_cfg(VenueId::SimA), true).unwrap();
            e.reconcile_all().await;
            e.step_once_for_test().await;
            let bid = e.tasks["m5-hij"].mm_syms["ETH"].bid_order.clone().unwrap();
            assert!((bid.qty - 0.1).abs() < 1e-6);
            sim.inject_foreign_position("ETH", 0.3);
            let delayed = e.event_rx.take();
            sim.push_bbo("ETH", bid.price - 0.05, bid.price + 0.10, 0.0);
            assert_eq!(sim.open_order_count(), 1);
            sim.set_fail_order_fills(true);
            e.stop_task_inner("m5-hij", true, "stop".into()).await.unwrap();
            let pending = e.tasks["m5-hij"].mm_syms["ETH"].pending_confirm_orders.clone();
            for ord in pending {
                let q = if ord.order_id == bid.order_id { bid.qty } else { 0.0 };
                e.resolve_pending_order_inner("m5-hij", ord.venue, &ord.order_id, q, ord.price)
                    .await
                    .unwrap();
            }
            sim.set_fail_order_fills(false);
            e.event_rx = delayed;
            for _ in 0..4 {
                e.step_once_for_test().await;
            }
            e.tick_mm_flatten_all("m5-hij", &make_cfg(VenueId::SimA), now_ms() + 3_000)
                .await;
            e.step_once_for_test().await;
            let net = sim
                .fetch_account_snapshot()
                .await
                .unwrap()
                .positions
                .iter()
                .find(|p| p.symbol == "ETH")
                .map(|p| p.qty)
                .unwrap_or_default();
            assert!(
                (net - 0.3).abs() < 1e-6,
                "04h: delayed WS fill after manual resolve must NOT double-flatten external 0.3 ETH, got {net}"
            );
            assert!(e.tasks["m5-hij"].mm_syms["ETH"].pos.qty.abs() < 1e-6);
            assert_eq!(e.tasks["m5-hij"].stored.status, TaskStatus::Stopped);
        }
    }
}
