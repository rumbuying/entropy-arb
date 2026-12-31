//! Mode A Basis-Convergence & Cashflow Ledger sidecar (`CARRY_BASIS_PLAN.md` v1.0).
//!
//! Phase 1 architecture:
//! - Strictly isolated from exchange write adapters (zero new write requests in `observe` mode).
//! - Consumes read-only copied snapshots of orderbooks, specs, risk, and carry state; never holds
//!   any shared lock across I/O and never touches `FundingCarryEngine::action`.
//! - Writes separate JSONL logs (`basis_events.jsonl`, `basis_ledger.jsonl`) and compact dashboard
//!   summary (`basis_observer_state.json`) via a failure-isolated bounded sink.

pub mod entry;
pub mod events;
pub mod exit;
pub mod history;
pub mod ledger;
pub mod quote;
pub mod state;
#[cfg(test)]
mod tests;

pub use entry::{
    evaluate_entry_second_score, EntryDecisionPoint, EntrySecondScoreResult, EntryShadowAction,
    FirstLegFillContext,
};
pub use events::{
    basis_config_digest, BasisEventEnvelope, BasisEventHeader, BasisEventSink, BasisSinkHealth,
    BASIS_EVENT_SCHEMA_VERSION,
};
pub use exit::{
    compute_hold_delta_usd, evaluate_exit_observation, expected_wait_net_funding_usd,
    ExitObservationDecision, ExitObservationResult, ExitPositionInput, ExitSignalWaitTracker,
    ExitTierEval, LegFundingSchedule, ThresholdEval,
};
pub use history::{
    size_bucket_usd, BasisHistoryStore, ExecMode, ExecutionCostEstimate, ExecutionEvidence,
    ExecutionStatsTracker, ExitSpreadForecast, HistoryGroupKey, SessionBucket, SpreadGridSample,
    WindowForecastStats,
};
pub use ledger::{
    attribute_window_leg_funding, compare_with_legacy_close, compute_close_cashflow,
    AccountingStatus, CashflowLedger, FeeSource, FillQtyInput, FundingSource, LegContractSpec,
    LedgerFillInput, LedgerFundingInput, LegacyCloseComparison, PositionLedgerSummary,
    RealizedCloseRecord,
};
pub use quote::{
    build_candidate_qty_grid, common_underlying_step, evaluate_pair_quote, floor_to_common_step,
    PairExecutableQuote, PairQuoteContext, PairQuoteError, QuoteDirection,
};
pub use state::{
    deterministic_legacy_position_id, validate_versioned_intent, CloseLegFill, CloseOutcome,
    IntentRejectReason, PartialCloseTracker, PartialCloseTransition, VersionedIntent,
};

use arb_core::{now_us, AssetClass, BookDepthSnapshot, CarryBasisConfig, VenueId};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Telemetry counters for live basis-convergence exit execution (`mode = "exit_live"`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BasisLiveExitStats {
    pub triggered: u64,
    pub filled_full: u64,
    pub filled_partial: u64,
    pub unfilled_maker: u64,
    pub skipped_busy: u64,
    pub skipped_stale: u64,
    pub skipped_rate_limit: u64,
    pub last_exit_symbol: Option<String>,
    pub last_exit_ts_us: Option<i64>,
    pub last_exit_tier: Option<String>,
}

/// Top scanned candidate cached for 60s background history sampling & Maker open funding lookup.
#[derive(Debug, Clone)]
pub struct CandidateSampleTarget {
    pub symbol: String,
    pub asset_class: AssetClass,
    pub short_venue: VenueId,
    pub long_venue: VenueId,
    pub target_notional_usd: f64,
    pub short_apr_pct: f64,
    pub long_apr_pct: f64,
    pub maker_leg: Option<VenueId>,
}

/// Confirmed, version-bound routine basis-convergence exit intent emitted in `exit_live` mode.
#[derive(Debug, Clone)]
pub struct LiveBasisExitIntent {
    pub versioned: VersionedIntent,
    pub symbol: String,
    pub short_venue: VenueId,
    pub long_venue: VenueId,
    pub tier_label: String,
    pub qty: f64,
    pub remaining_qty: f64,
    pub net_basis_bps: f64,
    pub required_net_basis_bps: f64,
    pub trade_net_pnl_usd: f64,
    pub expected_realizable_usd: f64,
}

/// Read-only dashboard snapshot persisted periodically to `{log_dir}/basis_observer_state.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BasisObserverStateSnapshot {
    pub schema_version: u32,
    pub mode: String,
    pub config_digest: String,
    pub updated_ts_us: i64,
    pub observe_interval_ms: u64,
    pub history_groups: usize,
    pub history_samples: usize,
    pub observation_ticks: u64,
    pub last_guard_detect_gap_sec: f64,
    pub max_guard_detect_gap_sec: f64,
    pub sink: BasisSinkHealth,
    #[serde(default)]
    pub live_exit_stats: BasisLiveExitStats,
    pub active_exit_views: Vec<BasisPositionView>,
    pub recent_entry_views: Vec<BasisEntryView>,
    pub ledger_positions: Vec<PositionLedgerSummary>,
    pub recent_legacy_diffs: Vec<LegacyCloseComparison>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BasisPositionView {
    pub position_id: String,
    pub position_version: u64,
    pub symbol: String,
    pub short_venue: VenueId,
    pub long_venue: VenueId,
    pub qty: f64,
    pub safe_reducible_cap_qty: f64,
    pub max_impact_feasible_qty: f64,
    pub original_decision: String,
    pub observed_action: ExitObservationDecision,
    pub full_tier_net_basis_bps: Option<f64>,
    pub full_tier_hold_delta_p75_usd: Option<f64>,
    pub full_tier_reject_reason: Option<String>,
    pub best_tier_label: Option<String>,
    pub best_tier_qty: Option<f64>,
    pub wait_secs_since_first_signal: f64,
    pub forecast_status: String,
    pub updated_ts_us: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BasisEntryView {
    pub ts_us: i64,
    pub decision_point: EntryDecisionPoint,
    pub symbol: String,
    pub short_venue: VenueId,
    pub long_venue: VenueId,
    pub is_topup: bool,
    pub target_qty: f64,
    pub original_eligible: bool,
    pub original_reason: String,
    pub exec_entry_spread_bps: Option<f64>,
    pub expected_net_p50_bps: Option<f64>,
    pub expected_net_p75_bps: Option<f64>,
    pub shadow_action: EntryShadowAction,
}

#[derive(Debug, Clone)]
struct DiskExitWatermark {
    ts_us: i64,
    position_version: u64,
    original_decision: String,
    action_sig: String,
    net_basis_bps: Option<f64>,
}

/// Lock-isolated runtime state for Mode A basis observation, cashflow accounting & live exit gating.
pub struct BasisObserver {
    pub cfg: CarryBasisConfig,
    pub config_digest: String,
    pub state_path: PathBuf,
    pub history_path: PathBuf,
    pub sink: Arc<BasisEventSink>,
    decision_seq: AtomicU64,
    observation_ticks: AtomicU64,
    pub ledger: Mutex<CashflowLedger>,
    pub history: Mutex<BasisHistoryStore>,
    pub exec_stats: Mutex<ExecutionStatsTracker>,
    pub wait_tracker: Mutex<ExitSignalWaitTracker>,
    pub candidate_targets: Mutex<Vec<CandidateSampleTarget>>,
    latest_exit_views: Mutex<HashMap<String, BasisPositionView>>,
    last_disk_exit: Mutex<HashMap<String, DiskExitWatermark>>,
    recent_entry_views: Mutex<VecDeque<BasisEntryView>>,
    recent_legacy_diffs: Mutex<VecDeque<LegacyCloseComparison>>,
    guard_gaps: Mutex<(f64, f64)>, // (last, max)
    live_confirm_since: Mutex<HashMap<(String, u64), i64>>,
    live_retry_until_us: Mutex<HashMap<String, i64>>,
    live_exit_ts_ring: Mutex<VecDeque<i64>>,
    pub live_exit_stats: Mutex<BasisLiveExitStats>,
}

impl BasisObserver {
    pub fn new(cfg: CarryBasisConfig, log_dir: &str) -> Arc<Self> {
        let config_digest = basis_config_digest(&cfg);
        let sink = BasisEventSink::new(
            log_dir,
            &cfg.event_log_file,
            &cfg.ledger_log_file,
            cfg.quote_queue_capacity,
            4096,
        );
        let history_path = PathBuf::from(log_dir).join(&cfg.history_file);
        let max_hist_h = cfg.history_hours.iter().copied().max().unwrap_or(72);
        let history = BasisHistoryStore::load_from_file(&history_path, now_us(), max_hist_h);
        Arc::new(Self {
            cfg,
            config_digest,
            state_path: PathBuf::from(log_dir).join("basis_observer_state.json"),
            history_path,
            sink,
            decision_seq: AtomicU64::new(1),
            observation_ticks: AtomicU64::new(0),
            ledger: Mutex::new(CashflowLedger::new()),
            history: Mutex::new(history),
            exec_stats: Mutex::new(ExecutionStatsTracker::new()),
            wait_tracker: Mutex::new(ExitSignalWaitTracker::new()),
            candidate_targets: Mutex::new(Vec::new()),
            latest_exit_views: Mutex::new(HashMap::new()),
            last_disk_exit: Mutex::new(HashMap::new()),
            recent_entry_views: Mutex::new(VecDeque::with_capacity(64)),
            recent_legacy_diffs: Mutex::new(VecDeque::with_capacity(64)),
            guard_gaps: Mutex::new((0.0, 0.0)),
            live_confirm_since: Mutex::new(HashMap::new()),
            live_retry_until_us: Mutex::new(HashMap::new()),
            live_exit_ts_ring: Mutex::new(VecDeque::with_capacity(32)),
            live_exit_stats: Mutex::new(BasisLiveExitStats::default()),
        })
    }

    pub fn persist_history(&self) {
        let h = self.history.lock();
        if h.total_samples() == 0 {
            return;
        }
        let _ = h.save_to_file(&self.history_path);
    }

    pub fn update_candidate_targets(&self, targets: Vec<CandidateSampleTarget>) {
        *self.candidate_targets.lock() = targets;
    }

    /// Look up cached live `(short_apr_pct, long_apr_pct)` for an entry pair when inside the Maker loop.
    pub fn lookup_candidate_apr(&self, symbol: &str, short_venue: VenueId, long_venue: VenueId) -> Option<(f64, f64)> {
        self.candidate_targets
            .lock()
            .iter()
            .find(|t| {
                t.symbol.eq_ignore_ascii_case(symbol)
                    && t.short_venue == short_venue
                    && t.long_venue == long_venue
            })
            .map(|t| (t.short_apr_pct, t.long_apr_pct))
    }

    /// Evaluate whether a `RecommendReduce` observation qualifies for live routine basis exit execution
    /// in `exit_live` mode (whitelist, net-basis floor + dynamic high-APR re-entry fee, sustained
    /// confirmation seconds, per-position retry cooldown, and rolling hourly rate limit).
    #[allow(clippy::too_many_arguments)]
    pub fn check_live_exit_intent(
        &self,
        position_id: &str,
        position_version: u64,
        symbol: &str,
        short_venue: VenueId,
        long_venue: VenueId,
        short_book_seq: u64,
        long_book_seq: u64,
        live_apr_pct: f64,
        min_entry_apr_pct: f64,
        roundtrip_fee_bps: f64,
        decision: &ExitObservationDecision,
        now_us_val: i64,
    ) -> Option<LiveBasisExitIntent> {
        if !self.cfg.mode.is_exit_live() || self.sink.is_fill_gap_active() {
            return None;
        }
        let sym_u = symbol.to_uppercase();
        if !self.cfg.live_exit_whitelist.is_empty()
            && !self
                .cfg
                .live_exit_whitelist
                .iter()
                .any(|w| w.eq_ignore_ascii_case(&sym_u))
        {
            return None;
        }

        let confirm_key = (position_id.to_string(), position_version);
        let ExitObservationDecision::RecommendReduce {
            tier_label,
            qty,
            remaining_qty,
            expected_realizable_usd,
            trade_net_pnl_usd,
            net_basis_bps,
            ..
        } = decision
        else {
            self.live_confirm_since.lock().remove(&confirm_key);
            return None;
        };

        // Dynamic re-entry cost guard: if the position's live APR is STILL high enough to re-open,
        // require the basis windfall to also cover the pair's roundtrip re-entry fee so we never churn!
        let dynamic_reentry_bps = if live_apr_pct >= min_entry_apr_pct {
            roundtrip_fee_bps.max(self.cfg.reentry_cost_bps).max(0.0)
        } else if self.cfg.apply_reentry_cost {
            self.cfg.reentry_cost_bps.max(0.0)
        } else {
            0.0
        };
        let req_bps = self.cfg.live_exit_min_threshold_bps.max(3.0) + dynamic_reentry_bps;
        if !(*trade_net_pnl_usd > 0.0 && *net_basis_bps >= req_bps && *qty > 1e-12) {
            self.live_confirm_since.lock().remove(&confirm_key);
            return None;
        }

        // Per-position retry cooldown after a recent attempt (checked BEFORE starting confirmation clock
        // so cooldown expiration still requires fresh sustained confirmation).
        if let Some(&until_us) = self.live_retry_until_us.lock().get(position_id) {
            if now_us_val < until_us {
                self.live_confirm_since.lock().remove(&confirm_key);
                return None;
            }
        }

        // Require sustained confirmation across consecutive ticks (eliminates 1-tick BBO flicker).
        let confirm_us = (self.cfg.live_exit_confirm_secs as i64) * 1_000_000;
        let sustained_ok = {
            let mut cs = self.live_confirm_since.lock();
            let first = *cs.entry(confirm_key).or_insert(now_us_val);
            now_us_val.saturating_sub(first) >= confirm_us
        };
        if !sustained_ok {
            return None;
        }

        // Rolling 60-minute portfolio rate limit.
        if self.cfg.live_exit_max_per_hour > 0 {
            let cutoff = now_us_val - 3_600_000_000;
            let mut ring = self.live_exit_ts_ring.lock();
            while ring.front().map(|&t| t < cutoff).unwrap_or(false) {
                ring.pop_front();
            }
            if ring.len() >= self.cfg.live_exit_max_per_hour as usize {
                self.live_exit_stats.lock().skipped_rate_limit += 1;
                return None;
            }
        }

        Some(LiveBasisExitIntent {
            versioned: VersionedIntent {
                decision_id: self.next_decision_id("live_exit"),
                position_id: position_id.to_string(),
                position_version,
                short_book_seq,
                long_book_seq,
                valid_until_us: now_us_val.saturating_add(5_000_000),
            },
            symbol: sym_u,
            short_venue,
            long_venue,
            tier_label: tier_label.clone(),
            qty: *qty,
            remaining_qty: *remaining_qty,
            net_basis_bps: *net_basis_bps,
            required_net_basis_bps: req_bps,
            trade_net_pnl_usd: *trade_net_pnl_usd,
            expected_realizable_usd: *expected_realizable_usd,
        })
    }

    pub fn record_live_exit_cooldown(&self, position_id: &str, now_us_val: i64) {
        let cd_us = (self.cfg.live_exit_retry_cooldown_sec.max(15) as i64) * 1_000_000;
        self.live_retry_until_us
            .lock()
            .insert(position_id.to_string(), now_us_val.saturating_add(cd_us));
        self.live_confirm_since
            .lock()
            .retain(|(pid, _), _| pid != position_id);
    }

    pub fn record_live_exit_fill_ts(&self, now_us_val: i64) {
        let cutoff = now_us_val - 3_600_000_000;
        let mut ring = self.live_exit_ts_ring.lock();
        while ring.front().map(|&t| t < cutoff).unwrap_or(false) {
            ring.pop_front();
        }
        ring.push_back(now_us_val);
    }

    pub fn next_decision_id(&self, prefix: &str) -> String {
        let seq = self.decision_seq.fetch_add(1, Ordering::Relaxed);
        format!("{prefix}-{}-{seq}", now_us())
    }

    pub fn record_guard_detect_gap(&self, gap_sec: f64) {
        if !gap_sec.is_finite() || gap_sec < 0.0 {
            return;
        }
        let mut g = self.guard_gaps.lock();
        g.0 = gap_sec;
        if gap_sec > g.1 {
            g.1 = gap_sec;
        }
    }

    pub fn inc_observation_tick(&self) -> u64 {
        self.observation_ticks.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn record_exit_observation(
        &self,
        position_id: &str,
        position_version: u64,
        ts_us: i64,
        res: &ExitObservationResult,
        short_book_depth: Option<&BookDepthSnapshot>,
        long_book_depth: Option<&BookDepthSnapshot>,
    ) {
        let full_tier = res.tiers.first();
        let full_net_bps = full_tier.and_then(|t| t.net_basis_bps);
        // Coarse category signature so floating-point fields (e.g. `max_impact` qty or
        // `InsufficientDepth { partial_vwap_px: ... }`) don't trigger spurious 1Hz re-writes.
        let action_sig = match &res.decision {
            ExitObservationDecision::RecommendReduce { tier_label, .. } => {
                format!("reduce:{tier_label}")
            }
            ExitObservationDecision::Wait { reason } => {
                let cat = reason.split(" {").next().unwrap_or(reason);
                format!("wait:{cat}")
            }
        };
        let is_recommend = matches!(res.decision, ExitObservationDecision::RecommendReduce { .. });
        // Evaluate at full 1Hz in memory & dashboard, while persisting disk JSONL on state/action
        // transitions, >=5bp moves (30s min), 30s dense capture during active reduce signals, or
        // 60s fixed-grid heartbeats (~140-180 MB/day raw -> ~10-12 MB/day gzipped!).
        let should_write_disk = {
            let mut wm = self.last_disk_exit.lock();
            let emit = match wm.get(position_id) {
                None => true,
                Some(prev) => {
                    let dt = ts_us.saturating_sub(prev.ts_us);
                    let basis_moved = match (prev.net_basis_bps, full_net_bps) {
                        (Some(a), Some(b)) => (a - b).abs() >= 5.0 && dt >= 30_000_000,
                        _ => false,
                    };
                    prev.position_version != position_version
                        || prev.original_decision != res.original_decision
                        || prev.action_sig != action_sig
                        || (is_recommend && dt >= 30_000_000)
                        || basis_moved
                        || dt >= 60_000_000
                }
            };
            if emit {
                wm.insert(
                    position_id.to_string(),
                    DiskExitWatermark {
                        ts_us,
                        position_version,
                        original_decision: res.original_decision.clone(),
                        action_sig,
                        net_basis_bps: full_net_bps,
                    },
                );
            }
            emit
        };

        if should_write_disk {
            let decision_id = self.next_decision_id("exit");
            let header = BasisEventHeader::new(
                ts_us,
                &self.config_digest,
                decision_id,
                Some(position_id.to_string()),
                position_version,
                &res.symbol,
                res.short_venue,
                res.long_venue,
            );
            let env = BasisEventEnvelope {
                event_kind: "exit_observation".to_string(),
                header,
                payload: json!({
                    "result": res,
                    "short_depth": short_book_depth,
                    "long_depth": long_book_depth,
                }),
            };
            let key = format!(
                "exit:{}:{}:{}",
                res.symbol,
                res.short_venue.as_str(),
                res.long_venue.as_str()
            );
            self.sink.enqueue_observation(key, &env);
        }

        let (best_lbl, best_qty) = match &res.decision {
            ExitObservationDecision::RecommendReduce {
                tier_label, qty, ..
            } => (Some(tier_label.clone()), Some(*qty)),
            ExitObservationDecision::Wait { .. } => (None, None),
        };
        let forecast_status = match &res.forecast {
            ExitSpreadForecast::Ready {
                completed_samples, ..
            } => format!("ready({completed_samples})"),
            ExitSpreadForecast::InsufficientHistory {
                available_samples,
                required_samples,
                ..
            } => format!("insufficient_history({available_samples}/{required_samples})"),
        };
        let view = BasisPositionView {
            position_id: position_id.to_string(),
            position_version,
            symbol: res.symbol.clone(),
            short_venue: res.short_venue,
            long_venue: res.long_venue,
            qty: res.strategy_pos_qty,
            safe_reducible_cap_qty: res.safe_reducible_cap_qty,
            max_impact_feasible_qty: res.max_impact_feasible_qty,
            original_decision: res.original_decision.clone(),
            observed_action: res.decision.clone(),
            full_tier_net_basis_bps: full_tier.and_then(|t| t.net_basis_bps),
            full_tier_hold_delta_p75_usd: full_tier.and_then(|t| t.hold_delta_p75_usd),
            full_tier_reject_reason: full_tier.and_then(|t| t.reject_reason.clone()),
            best_tier_label: best_lbl,
            best_tier_qty: best_qty,
            wait_secs_since_first_signal: res.wait_secs_since_first_signal,
            forecast_status,
            updated_ts_us: ts_us,
        };
        self.latest_exit_views
            .lock()
            .insert(position_id.to_string(), view);
    }

    pub fn prune_closed_exit_views(&self, active_position_ids: &[String]) {
        self.latest_exit_views
            .lock()
            .retain(|pid, _| active_position_ids.contains(pid));
        self.last_disk_exit
            .lock()
            .retain(|pid, _| active_position_ids.contains(pid));
        self.live_confirm_since
            .lock()
            .retain(|(pid, _), _| active_position_ids.contains(pid));
        self.live_retry_until_us
            .lock()
            .retain(|pid, _| active_position_ids.contains(pid));
    }

    pub fn record_entry_observation(
        &self,
        position_id: Option<String>,
        position_version: u64,
        ts_us: i64,
        res: &EntrySecondScoreResult,
        short_book_depth: Option<&BookDepthSnapshot>,
        long_book_depth: Option<&BookDepthSnapshot>,
    ) {
        let decision_id = self.next_decision_id("entry");
        let header = BasisEventHeader::new(
            ts_us,
            &self.config_digest,
            decision_id,
            position_id,
            position_version,
            &res.symbol,
            res.short_venue,
            res.long_venue,
        );
        let env = BasisEventEnvelope {
            event_kind: "entry_observation".to_string(),
            header,
            payload: json!({
                "result": res,
                "short_depth": short_book_depth,
                "long_depth": long_book_depth,
            }),
        };
        let key = format!(
            "entry:{:?}:{}:{}:{}",
            res.decision_point,
            res.symbol,
            res.short_venue.as_str(),
            res.long_venue.as_str()
        );
        self.sink.enqueue_observation(key, &env);

        let mut views = self.recent_entry_views.lock();
        if views.len() >= 48 {
            views.pop_front();
        }
        views.push_back(BasisEntryView {
            ts_us,
            decision_point: res.decision_point,
            symbol: res.symbol.clone(),
            short_venue: res.short_venue,
            long_venue: res.long_venue,
            is_topup: res.is_topup,
            target_qty: res.target_qty,
            original_eligible: res.original_eligible,
            original_reason: res.original_reason.clone(),
            exec_entry_spread_bps: res.exec_entry_spread_bps,
            expected_net_p50_bps: res.expected_net_p50_bps,
            expected_net_p75_bps: res.expected_net_p75_bps,
            shadow_action: res.shadow_action.clone(),
        });
    }

    pub fn record_ledger_fill_event(
        &self,
        position_version: u64,
        short_venue: VenueId,
        long_venue: VenueId,
        fill: &LedgerFillInput,
    ) {
        let decision_id = self.next_decision_id("fill");
        let header = BasisEventHeader::new(
            fill.recv_ts_us.max(fill.exchange_ts_us),
            &self.config_digest,
            decision_id,
            Some(fill.position_id.clone()),
            position_version,
            &fill.symbol,
            short_venue,
            long_venue,
        );
        let env = BasisEventEnvelope {
            event_kind: "ledger_fill".to_string(),
            header,
            payload: json!(fill),
        };
        self.sink.enqueue_ledger(&env);
    }

    pub fn record_legacy_close_diff(
        &self,
        position_version: u64,
        short_venue: VenueId,
        long_venue: VenueId,
        diff: LegacyCloseComparison,
    ) {
        let decision_id = self.next_decision_id("close_diff");
        let header = BasisEventHeader::new(
            diff.close_ts_us,
            &self.config_digest,
            decision_id,
            Some(diff.position_id.clone()),
            position_version,
            &diff.symbol,
            short_venue,
            long_venue,
        );
        let env = BasisEventEnvelope {
            event_kind: "close_legacy_diff".to_string(),
            header,
            payload: json!(&diff),
        };
        self.sink.enqueue_ledger(&env);

        let mut diffs = self.recent_legacy_diffs.lock();
        if diffs.len() >= 64 {
            diffs.pop_front();
        }
        diffs.push_back(diff);
    }

    pub fn snapshot(&self) -> BasisObserverStateSnapshot {
        let (last_gap, max_gap) = *self.guard_gaps.lock();
        let (hist_groups, hist_samples) = {
            let h = self.history.lock();
            (h.total_groups(), h.total_samples())
        };
        let mut active_exit_views: Vec<BasisPositionView> =
            self.latest_exit_views.lock().values().cloned().collect();
        active_exit_views.sort_by(|a, b| a.symbol.cmp(&b.symbol));
        let recent_entry_views: Vec<BasisEntryView> =
            self.recent_entry_views.lock().iter().rev().cloned().collect();
        let ledger_positions = self.ledger.lock().all_summaries();
        let recent_legacy_diffs: Vec<LegacyCloseComparison> = self
            .recent_legacy_diffs
            .lock()
            .iter()
            .rev()
            .cloned()
            .collect();

        BasisObserverStateSnapshot {
            schema_version: BASIS_EVENT_SCHEMA_VERSION,
            mode: self.cfg.mode.as_str().to_string(),
            config_digest: self.config_digest.clone(),
            updated_ts_us: now_us(),
            observe_interval_ms: self.cfg.observe_interval_ms,
            history_groups: hist_groups,
            history_samples: hist_samples,
            observation_ticks: self.observation_ticks.load(Ordering::Relaxed),
            last_guard_detect_gap_sec: last_gap,
            max_guard_detect_gap_sec: max_gap,
            sink: self.sink.health(),
            live_exit_stats: self.live_exit_stats.lock().clone(),
            active_exit_views,
            recent_entry_views,
            ledger_positions,
            recent_legacy_diffs,
        }
    }

    /// Best-effort atomic persistence of compact dashboard snapshot (never blocks or panics on IO error).
    pub fn persist_snapshot(&self) {
        let snap = self.snapshot();
        let Ok(json_str) = serde_json::to_string_pretty(&snap) else {
            return;
        };
        if let Some(parent) = self.state_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let tmp = self.state_path.with_extension("json.tmp");
        if std::fs::write(&tmp, json_str).is_ok() {
            let _ = std::fs::rename(&tmp, &self.state_path);
        }
    }
}
