use crate::types::{AssetClass, VenueId};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BotConfig {
    pub general: GeneralConfig,
    pub risk: RiskConfig,
    pub maker: MakerStrategyConfig,
    #[serde(default)]
    pub carry: CarryStrategyConfig,
    pub telemetry: TelemetryConfig,
    pub symbols: Vec<SymbolConfig>,
}

/// Mode A — 24/7 Cross-Venue Funding-Rate + Basis Carry Allocator configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CarryStrategyConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Scan & rebalance cadence in seconds (default 300s = 5 min; ultra-low write rate)
    #[serde(default = "default_carry_rebalance_sec")]
    pub rebalance_interval_sec: u64,
    /// Maximum simultaneous Delta-neutral Carry pairs held (Crypto slots when `max_equity_positions > 0`)
    #[serde(default = "default_carry_max_positions")]
    pub max_active_positions: usize,
    /// Dedicated simultaneous slot cap for US-Equity Carry pairs (0 = share `max_active_positions`)
    #[serde(default)]
    pub max_equity_positions: usize,
    /// Target per-leg notional in USD (middle APR tier, e.g. $300/leg)
    #[serde(default = "default_carry_notional_usd")]
    pub position_notional_usd: f64,
    /// APR-tiered sizing: composite APR >= high_apr_threshold_pct (with durable hist >= 30%) uses `high_apr_notional_usd` (0 = disabled)
    #[serde(default = "default_carry_high_apr_threshold")]
    pub high_apr_threshold_pct: f64,
    #[serde(default)]
    pub high_apr_notional_usd: f64,
    /// APR-tiered sizing: composite APR < low_apr_threshold_pct uses `low_apr_notional_usd` (0 = disabled)
    #[serde(default = "default_carry_low_apr_threshold")]
    pub low_apr_threshold_pct: f64,
    #[serde(default)]
    pub low_apr_notional_usd: f64,
    /// Boot-time multi-venue market auto-discovery (merges live cross-venue overlaps while strictly respecting `ignored_symbols`)
    #[serde(default)]
    pub auto_discover_candidates: bool,
    #[serde(default = "default_carry_auto_max_crypto")]
    pub auto_discover_max_crypto: usize,
    #[serde(default = "default_carry_auto_max_equity")]
    pub auto_discover_max_equity: usize,
    #[serde(default = "default_carry_auto_min_vol")]
    pub auto_discover_min_24h_vol_usd: f64,
    /// Low-frequency Maker ALO entry/exit on the non-Lighter leg + immediate 1-shot Taker hedge on the partner leg.
    /// NEVER posts Maker on Lighter so shared Lighter Nonce/RPM with perp-vol-rs stays completely undisturbed!
    #[serde(default)]
    pub maker_exec_enabled: bool,
    /// Max seconds to rest a Carry Maker ALO order before cancelling (open aborts; routine close optionally falls back to Taker)
    #[serde(default = "default_carry_maker_wait_secs")]
    pub maker_wait_secs: u64,
    /// Minimum seconds between passive BBO refreshes on a resting Carry Maker order (ultra-low write cadence)
    #[serde(default = "default_carry_maker_requote_secs")]
    pub maker_requote_interval_secs: u64,
    /// Instant Toxic Pull (bps): cancel resting Carry Maker ALO immediately if Binance Futures jumps >= this
    /// adversely against our resting side (exploits HL Cancel-First priority!). <= 0 disables.
    #[serde(default = "default_carry_maker_leader_toxic_pull_bps")]
    pub maker_leader_toxic_pull_bps: f64,
    /// Favorable Fast Chase (bps): if Binance runs >= this in the favorable direction after >= 2s resting,
    /// fast-requote instead of waiting the full 10s interval behind BBO. <= 0 disables.
    #[serde(default = "default_carry_maker_leader_chase_bps")]
    pub maker_leader_chase_bps: f64,
    /// Post-toxic-pull settle wait (ms) so slow DEX BBO (hl-main/popdex) absorbs the Binance jump before re-quoting
    #[serde(default = "default_carry_maker_toxic_settle_ms")]
    pub maker_toxic_settle_ms: u64,
    /// When a routine Maker exit times out unfilled, fall back to Taker IOC so exits never stall
    #[serde(default = "default_true")]
    pub maker_fallback_to_taker_on_close: bool,
    /// When a Maker open times out unfilled, fall back to dual-Taker ONLY if live crossing entry basis
    /// >= full dual-Taker round-trip fees + this profit buffer (bps) with tight spreads & deep books (< 0 disables)
    #[serde(default = "default_carry_maker_open_fallback_buf")]
    pub maker_open_taker_fallback_buffer_bps: f64,
    /// Minimum live annualized funding spread (%) to enter a new Carry position
    #[serde(default = "default_carry_min_entry_apr")]
    pub min_entry_apr_pct: f64,
    /// Minimum 24h/72h persistent annualized funding spread (%) to filter fleeting 1h spikes
    #[serde(default = "default_carry_min_hist_apr")]
    pub min_hist_apr_pct: f64,
    /// Minimum 72h annualized funding spread (%) to filter 1-day spikes (0 = disabled; bypassed by basis-hybrid or >= 80% hist24)
    #[serde(default)]
    pub min_hist72_apr_pct: f64,
    /// Exit when BOTH live and historical APR decay below this threshold (after min_hold_hours)
    #[serde(default = "default_carry_exit_apr")]
    pub exit_apr_pct: f64,
    /// Immediate flip-exit threshold (even before min_hold_hours) when live APR turns sharply negative
    #[serde(default = "default_carry_flip_exit_apr")]
    pub flip_exit_apr_pct: f64,
    /// Minimum hours to hold before rotating on soft APR decay (prevents fee churn)
    #[serde(default = "default_carry_min_hold_hours")]
    pub min_hold_hours: f64,
    /// Maximum adverse crossing basis (bps) tolerated at entry (short_bid / long_ask - 1 >= -max)
    #[serde(default = "default_carry_max_adverse_basis_bps")]
    pub max_entry_adverse_basis_bps: f64,
    /// Maximum fee + basis payback horizon in hours to enter
    #[serde(default = "default_carry_max_payback_hours")]
    pub max_payback_hours: f64,
    /// Minimum 24h notional volume (USD) required on venues reporting volume (HL/Arcus/IO)
    #[serde(default = "default_carry_min_vol_usd")]
    pub min_24h_vol_usd: f64,
    /// Maximum L1 bid-ask spread (bps) allowed on either leg at entry
    #[serde(default = "default_carry_max_leg_spread_bps")]
    pub max_leg_spread_bps: f64,
    /// IOC taker slippage buffer (bps) for Carry entries & exits
    #[serde(default = "default_carry_slippage_bps")]
    pub slippage_bps: f64,
    /// Seconds to wait between sequential Carry entries (respects HL/Arcus 1/10s drip pools)
    #[serde(default = "default_carry_entry_spacing_sec")]
    pub entry_spacing_sec: u64,
    /// Lock in basis take-profit (bps net of fees) if live funding also softens below 12% APR
    #[serde(default = "default_carry_tp_basis_bps")]
    pub take_profit_basis_bps: f64,
    /// Single-leg anti-liquidation valve: auto-close dual legs if either venue free margin ratio drops below this (e.g. 0.22 = 22%)
    #[serde(default = "default_carry_emergency_margin_ratio")]
    pub emergency_free_margin_ratio: f64,
    /// Single-leg anti-liquidation valve: auto-close dual legs if short leg rises >= +pct% (or long drops <= -pct%) from entry
    #[serde(default = "default_carry_max_adverse_move_pct")]
    pub max_adverse_move_pct: f64,
    /// Single-leg anti-liquidation valve: auto-close dual legs if on-chain liquidation distance drops below this % (e.g. 45%)
    #[serde(default = "default_carry_min_liq_dist_pct")]
    pub min_liq_distance_pct: f64,
    /// Basis-Carry Hybrid: allow opening a pair when net entry basis (`entry_basis_bps - roundtrip_fee_bps`) >= this threshold (0 = disabled)
    #[serde(default = "default_carry_basis_entry_min_net_bps")]
    pub basis_entry_min_net_bps: f64,
    /// Basis-Carry Hybrid: minimum live funding APR (%) required as tailwind for basis-triggered entry
    #[serde(default = "default_carry_basis_entry_min_live_apr")]
    pub basis_entry_min_live_apr_pct: f64,
    /// Basis-Carry Hybrid: minimum historical funding APR (%) required for basis-triggered entry
    #[serde(default)]
    pub basis_entry_min_hist_apr_pct: f64,
    /// Dynamic capital pool balancing: ranking bonus/penalty (+/- APR%) favouring idle margin pools over congested pools
    #[serde(default = "default_carry_capital_balance_bonus_apr")]
    pub capital_balance_bonus_apr: f64,
    /// Dynamic notional down-scaling floor (USD) when a tight margin pool cannot fit full target notional (0 = disabled)
    #[serde(default = "default_carry_min_scaled_notional_usd")]
    pub min_scaled_notional_usd: f64,
    /// Two-sided extreme funding risk: bleeding paying-leg APR (%) above which progressive score discount & 12h payback cap start
    #[serde(default = "default_carry_bleeding_leg_warn_apr")]
    pub bleeding_leg_warn_apr_pct: f64,
    /// Deep bleeding-leg APR (%) threshold (e.g. short leg < -50% or long leg > +50%) triggering spread/bleed ratio gate & size cap
    #[serde(default = "default_carry_deep_bleeding_leg_apr")]
    pub deep_bleeding_leg_apr_pct: f64,
    /// Minimum required live_apr / bleeding_leg_apr ratio when bleeding_leg_apr >= deep_bleeding_leg_apr_pct (0 = disabled)
    #[serde(default = "default_carry_bleeding_min_spread_ratio")]
    pub bleeding_leg_min_spread_ratio: f64,
    /// Hard ceiling on single paying-leg bleeding APR (%) — blocks entry into extreme two-sided traps like -142% vs -171% (0 = disabled)
    #[serde(default = "default_carry_max_bleeding_leg_apr")]
    pub max_bleeding_leg_apr_pct: f64,
    /// Two-sided gross absolute funding sum (`|short_apr| + |long_apr|`) above which additional score haircut applies (0 = disabled)
    #[serde(default = "default_carry_gross_funding_warn_apr")]
    pub gross_funding_warn_apr_pct: f64,
    /// Severe persistent funding-flip exit APR (%) that bypasses `hist24 < 0` after `severe_flip_min_streak` stale scans (0 = disabled)
    #[serde(default = "default_carry_severe_flip_exit_apr")]
    pub severe_flip_exit_apr_pct: f64,
    /// Consecutive 5-min stale/inverted scans required before `funding_flip_severe` fires (default 12 = 60 min)
    #[serde(default = "default_carry_severe_flip_min_streak")]
    pub severe_flip_min_streak: u32,
    /// Minimum hold hours before zombie 0%-APR escape (`apr_decay_zombie`) may trigger
    #[serde(default = "default_carry_zombie_min_hours")]
    pub zombie_exit_min_hours: f64,
    /// Consecutive 5-min stale scans required for zombie escape (default 72 = 6 hours of dead APR)
    #[serde(default = "default_carry_zombie_min_streak")]
    pub zombie_exit_min_streak: u32,
    /// Low-APR profit harvest (`low_apr_take_profit`): consecutive 5-min stale (<3% live APR) scans required (0 = disabled, default 6 = 30 min)
    #[serde(default = "default_carry_low_apr_tp_min_streak")]
    pub low_apr_tp_min_streak: u32,
    /// Low-APR profit harvest Path 1: min hold hours when net RT basis alone is already >= `low_apr_tp_min_net_basis_bps`
    #[serde(default = "default_carry_low_apr_tp_min_hold_hours")]
    pub low_apr_tp_min_hold_hours: f64,
    /// Low-APR profit harvest Path 1: min net basis after RT fees (bps) required to lock profit early on dead APR
    #[serde(default = "default_carry_low_apr_tp_min_net_basis_bps")]
    pub low_apr_tp_min_net_basis_bps: f64,
    /// Low-APR profit harvest Path 2: min hold hours to harvest positive unrealized basis + accrued funding regardless of lagging 24h APR
    #[serde(default = "default_carry_low_apr_tp_harvest_min_hours")]
    pub low_apr_tp_harvest_min_hours: f64,
    /// Low-APR profit harvest Path 2: min total realized net profit (net basis + accrued funding, bps) required to harvest on dead APR
    #[serde(default = "default_carry_low_apr_tp_min_total_net_bps")]
    pub low_apr_tp_min_total_net_bps: f64,
    /// Dynamic adverse entry-basis allowance (bps) for durable high-APR (>= 45% hist, <= 10bp RT fee, non-bleeding) pairs
    #[serde(default = "default_carry_high_apr_max_adverse_basis")]
    pub high_apr_max_adverse_basis_bps: f64,
    /// Dynamic adverse entry-basis allowance (bps) when hist >= 60% or involving an idle pool (>= 75% free margin) with hist >= 45%
    #[serde(default = "default_carry_idle_pool_max_adverse_basis")]
    pub idle_pool_max_adverse_basis_bps: f64,
    /// Consecutive Maker open timeouts on the same pair before applying a cooldown (0 = disabled)
    #[serde(default = "default_carry_maker_skip_cooldown_streak")]
    pub maker_skip_cooldown_streak: u32,
    /// Cooldown duration (seconds) after hitting `maker_skip_cooldown_streak` so other candidates get the 55s Maker slot
    #[serde(default = "default_carry_maker_skip_cooldown_secs")]
    pub maker_skip_cooldown_secs: u64,
    /// Optional allowlist of venues permitted for NEW Carry opens/top-ups (empty = allow all connected venues).
    /// Already-open positions on non-listed venues remain fully monitored, reconciled, and cleanly exited.
    #[serde(default)]
    pub entry_allowed_venues: Vec<VenueId>,
    /// Default max round-trip fee (bps) for routine Carry opens before requiring high entry basis or >=80% hist APR.
    #[serde(default = "default_carry_max_default_rt_fee_bps")]
    pub max_default_rt_fee_bps: f64,
    /// Mode A Basis-Convergence & Cashflow Ledger sidecar configuration (omitting `[carry.basis]` keeps it off).
    #[serde(default)]
    pub basis: CarryBasisConfig,
    /// Curated liquid Carry universe (strictly disjoint from Mode B & ignored_symbols)
    #[serde(default)]
    pub candidates: Vec<CarryCandidateConfig>,
}

/// Basis convergence sidecar mode: `off`, `observe` (read-only), or `exit_live` (live routine basis exits + read-only entry observation).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BasisMode {
    #[default]
    Off,
    Observe,
    ExitLive,
}

impl BasisMode {
    pub fn as_str(self) -> &'static str {
        match self {
            BasisMode::Off => "off",
            BasisMode::Observe => "observe",
            BasisMode::ExitLive => "exit_live",
        }
    }

    /// True whenever the basis sidecar is active (`observe` or `exit_live`).
    pub fn is_active(self) -> bool {
        matches!(self, BasisMode::Observe | BasisMode::ExitLive)
    }

    pub fn is_observe(self) -> bool {
        matches!(self, BasisMode::Observe)
    }

    /// True when live routine basis-convergence exit/partial-reduce execution is armed.
    pub fn is_exit_live(self) -> bool {
        matches!(self, BasisMode::ExitLive)
    }
}

/// Optional `[carry.basis]` configuration for Mode A cashflow accounting, observation & live basis exits.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CarryBasisConfig {
    /// Sidecar operating mode: `"off"`, `"observe"`, or `"exit_live"`.
    #[serde(default)]
    pub mode: BasisMode,
    /// Read-only observation cadence for open positions (ms, default 1000ms = 1Hz).
    #[serde(default = "default_basis_observe_interval_ms")]
    pub observe_interval_ms: u64,
    /// Rolling history windows (hours) for same-direction, same-size exit spread distributions.
    #[serde(default = "default_basis_history_hours")]
    pub history_hours: Vec<u64>,
    /// Fixed forward holding horizon (minutes) for round-1 exit-spread forecast (default 60m).
    #[serde(default = "default_basis_forecast_minutes")]
    pub forecast_minutes: u64,
    /// Expected carry holding horizon (hours) used to credit funding against 4-leg fees in entry second-score observation (default 24h).
    #[serde(default = "default_basis_entry_eval_hold_hours")]
    pub entry_eval_hold_hours: f64,
    /// Candidate partial-exit size tiers as percentages of safe reducible qty (default `[100, 50, 25]`).
    #[serde(default = "default_basis_exit_sizes_pct")]
    pub exit_sizes_pct: Vec<u8>,
    /// Experimental take-profit net-basis thresholds (bps) recorded side-by-side (default `[5.0, 15.0]`).
    #[serde(default = "default_basis_exit_tp_thresholds_bps")]
    pub exit_tp_thresholds_bps: Vec<f64>,
    /// Separate forecast error buffer (bps) required before recommending an early basis exit.
    #[serde(default = "default_basis_exit_error_buffer_bps")]
    pub exit_error_buffer_bps: f64,
    /// Max L2 sweep impact constraint (bps vs BBO) on either leg for partial-exit candidate tiers.
    #[serde(default = "default_basis_max_exit_impact_bps")]
    pub max_exit_impact_bps: f64,
    /// Maximum allowed timestamp skew (ms) between the two legs' order books.
    #[serde(default = "default_basis_max_leg_skew_ms")]
    pub max_leg_skew_ms: i64,
    /// Maximum allowed age (ms) of USDT/USD FX quote for cross-currency pairs.
    #[serde(default = "default_basis_fx_stale_ms")]
    pub fx_stale_ms: i64,
    /// Minimum completed historical horizon samples required before emitting a non-`insufficient_history` forecast.
    #[serde(default = "default_basis_min_history_samples")]
    pub min_history_samples: usize,
    /// Bounded capacity of the coalescing quote/decision observation queue.
    #[serde(default = "default_basis_quote_queue_capacity")]
    pub quote_queue_capacity: usize,
    /// Separate JSONL event file written under `telemetry.log_dir`.
    #[serde(default = "default_basis_event_log_file")]
    pub event_log_file: String,
    /// Separate JSONL cashflow ledger file written under `telemetry.log_dir`.
    #[serde(default = "default_basis_ledger_log_file")]
    pub ledger_log_file: String,
    /// Persisted 60s rolling spread history file under `telemetry.log_dir` (survives restarts).
    #[serde(default = "default_basis_history_file")]
    pub history_file: String,
    /// Number of top scanned non-held candidates continuously sampled on the 60s history grid.
    #[serde(default = "default_basis_candidate_history_limit")]
    pub candidate_history_limit: usize,
    /// Number of L2 levels captured per side on observation snapshots for offline replay.
    #[serde(default = "default_basis_depth_levels_recorded")]
    pub depth_levels_recorded: usize,
    /// Optional expected re-entry cost (bps) when evaluating early take-profit on pairs likely to re-enter.
    #[serde(default)]
    pub reentry_cost_bps: f64,
    /// Whether to require covering `reentry_cost_bps` in candidate TP evaluation.
    #[serde(default)]
    pub apply_reentry_cost: bool,
    /// Minimum net basis (bps, after all fees) required to trigger a live basis exit in `exit_live` mode (default 10.0bp).
    #[serde(default = "default_basis_live_exit_min_threshold_bps")]
    pub live_exit_min_threshold_bps: f64,
    /// Continuous confirmation duration (seconds) a `RecommendReduce` signal must hold before firing a live exit (default 3s).
    #[serde(default = "default_basis_live_exit_confirm_secs")]
    pub live_exit_confirm_secs: u64,
    /// Per-position cooldown (seconds) after any live basis exit attempt (filled partial or unfilled maker) before retrying (default 90s).
    #[serde(default = "default_basis_live_exit_retry_cooldown_sec")]
    pub live_exit_retry_cooldown_sec: u64,
    /// Per-symbol reopen cooldown (seconds) after a full live basis exit to prevent close->reopen fee churn (default 1800s = 30m).
    #[serde(default = "default_basis_live_exit_reopen_cooldown_sec")]
    pub live_exit_reopen_cooldown_sec: u64,
    /// Hard rolling 60-minute cap on live basis exit executions across the portfolio (default 6/hr).
    #[serde(default = "default_basis_live_exit_max_per_hour")]
    pub live_exit_max_per_hour: u32,
    /// Optional uppercase symbol whitelist for `exit_live` mode (empty = all active carry positions eligible).
    #[serde(default)]
    pub live_exit_whitelist: Vec<String>,
}

impl Default for CarryBasisConfig {
    fn default() -> Self {
        Self {
            mode: BasisMode::Off,
            observe_interval_ms: default_basis_observe_interval_ms(),
            history_hours: default_basis_history_hours(),
            forecast_minutes: default_basis_forecast_minutes(),
            entry_eval_hold_hours: default_basis_entry_eval_hold_hours(),
            exit_sizes_pct: default_basis_exit_sizes_pct(),
            exit_tp_thresholds_bps: default_basis_exit_tp_thresholds_bps(),
            exit_error_buffer_bps: default_basis_exit_error_buffer_bps(),
            max_exit_impact_bps: default_basis_max_exit_impact_bps(),
            max_leg_skew_ms: default_basis_max_leg_skew_ms(),
            fx_stale_ms: default_basis_fx_stale_ms(),
            min_history_samples: default_basis_min_history_samples(),
            quote_queue_capacity: default_basis_quote_queue_capacity(),
            event_log_file: default_basis_event_log_file(),
            ledger_log_file: default_basis_ledger_log_file(),
            history_file: default_basis_history_file(),
            candidate_history_limit: default_basis_candidate_history_limit(),
            depth_levels_recorded: default_basis_depth_levels_recorded(),
            reentry_cost_bps: 0.0,
            apply_reentry_cost: false,
            live_exit_min_threshold_bps: default_basis_live_exit_min_threshold_bps(),
            live_exit_confirm_secs: default_basis_live_exit_confirm_secs(),
            live_exit_retry_cooldown_sec: default_basis_live_exit_retry_cooldown_sec(),
            live_exit_reopen_cooldown_sec: default_basis_live_exit_reopen_cooldown_sec(),
            live_exit_max_per_hour: default_basis_live_exit_max_per_hour(),
            live_exit_whitelist: Vec::new(),
        }
    }
}

impl Default for CarryStrategyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            rebalance_interval_sec: default_carry_rebalance_sec(),
            max_active_positions: default_carry_max_positions(),
            max_equity_positions: 0,
            position_notional_usd: default_carry_notional_usd(),
            high_apr_threshold_pct: default_carry_high_apr_threshold(),
            high_apr_notional_usd: 0.0,
            low_apr_threshold_pct: default_carry_low_apr_threshold(),
            low_apr_notional_usd: 0.0,
            auto_discover_candidates: false,
            auto_discover_max_crypto: default_carry_auto_max_crypto(),
            auto_discover_max_equity: default_carry_auto_max_equity(),
            auto_discover_min_24h_vol_usd: default_carry_auto_min_vol(),
            maker_exec_enabled: false,
            maker_wait_secs: default_carry_maker_wait_secs(),
            maker_requote_interval_secs: default_carry_maker_requote_secs(),
            maker_leader_toxic_pull_bps: default_carry_maker_leader_toxic_pull_bps(),
            maker_leader_chase_bps: default_carry_maker_leader_chase_bps(),
            maker_toxic_settle_ms: default_carry_maker_toxic_settle_ms(),
            maker_fallback_to_taker_on_close: true,
            maker_open_taker_fallback_buffer_bps: default_carry_maker_open_fallback_buf(),
            min_entry_apr_pct: default_carry_min_entry_apr(),
            min_hist_apr_pct: default_carry_min_hist_apr(),
            min_hist72_apr_pct: 0.0,
            exit_apr_pct: default_carry_exit_apr(),
            flip_exit_apr_pct: default_carry_flip_exit_apr(),
            min_hold_hours: default_carry_min_hold_hours(),
            max_entry_adverse_basis_bps: default_carry_max_adverse_basis_bps(),
            max_payback_hours: default_carry_max_payback_hours(),
            min_24h_vol_usd: default_carry_min_vol_usd(),
            max_leg_spread_bps: default_carry_max_leg_spread_bps(),
            slippage_bps: default_carry_slippage_bps(),
            entry_spacing_sec: default_carry_entry_spacing_sec(),
            take_profit_basis_bps: default_carry_tp_basis_bps(),
            emergency_free_margin_ratio: default_carry_emergency_margin_ratio(),
            max_adverse_move_pct: default_carry_max_adverse_move_pct(),
            min_liq_distance_pct: default_carry_min_liq_dist_pct(),
            basis_entry_min_net_bps: default_carry_basis_entry_min_net_bps(),
            basis_entry_min_live_apr_pct: default_carry_basis_entry_min_live_apr(),
            basis_entry_min_hist_apr_pct: 0.0,
            capital_balance_bonus_apr: default_carry_capital_balance_bonus_apr(),
            min_scaled_notional_usd: default_carry_min_scaled_notional_usd(),
            bleeding_leg_warn_apr_pct: default_carry_bleeding_leg_warn_apr(),
            deep_bleeding_leg_apr_pct: default_carry_deep_bleeding_leg_apr(),
            bleeding_leg_min_spread_ratio: default_carry_bleeding_min_spread_ratio(),
            max_bleeding_leg_apr_pct: default_carry_max_bleeding_leg_apr(),
            gross_funding_warn_apr_pct: default_carry_gross_funding_warn_apr(),
            severe_flip_exit_apr_pct: default_carry_severe_flip_exit_apr(),
            severe_flip_min_streak: default_carry_severe_flip_min_streak(),
            zombie_exit_min_hours: default_carry_zombie_min_hours(),
            zombie_exit_min_streak: default_carry_zombie_min_streak(),
            low_apr_tp_min_streak: default_carry_low_apr_tp_min_streak(),
            low_apr_tp_min_hold_hours: default_carry_low_apr_tp_min_hold_hours(),
            low_apr_tp_min_net_basis_bps: default_carry_low_apr_tp_min_net_basis_bps(),
            low_apr_tp_harvest_min_hours: default_carry_low_apr_tp_harvest_min_hours(),
            low_apr_tp_min_total_net_bps: default_carry_low_apr_tp_min_total_net_bps(),
            high_apr_max_adverse_basis_bps: default_carry_high_apr_max_adverse_basis(),
            idle_pool_max_adverse_basis_bps: default_carry_idle_pool_max_adverse_basis(),
            maker_skip_cooldown_streak: default_carry_maker_skip_cooldown_streak(),
            maker_skip_cooldown_secs: default_carry_maker_skip_cooldown_secs(),
            entry_allowed_venues: Vec::new(),
            max_default_rt_fee_bps: default_carry_max_default_rt_fee_bps(),
            basis: CarryBasisConfig::default(),
            candidates: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CarryCandidateConfig {
    pub symbol: String,
    pub venues: Vec<VenueId>,
    #[serde(default = "default_asset_class_crypto")]
    pub asset_class: AssetClass,
    #[serde(default)]
    pub lighter_symbol: Option<String>,
    #[serde(default)]
    pub lighter_main_symbol: Option<String>,
    #[serde(default)]
    pub arcus_symbol: Option<String>,
    #[serde(default)]
    pub entropy_symbol: Option<String>,
    #[serde(default)]
    pub popdex_symbol: Option<String>,
    #[serde(default)]
    pub bulk_symbol: Option<String>,
    #[serde(default)]
    pub backpack_symbol: Option<String>,
    #[serde(default)]
    pub ondo_symbol: Option<String>,
    #[serde(default)]
    pub xyz_symbol: Option<String>,
}

fn default_asset_class_crypto() -> AssetClass {
    AssetClass::Crypto
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneralConfig {
    #[serde(default = "default_lighter_so")]
    pub lighter_signer_so: String,
    #[serde(default = "default_reconcile_sec")]
    pub reconcile_sec: u64,
    #[serde(default = "default_reconcile_grace_sec")]
    pub reconcile_grace_sec: u64,
    #[serde(default = "default_funding_poll_sec")]
    pub funding_poll_sec: u64,
    #[serde(default = "default_book_stale_ms")]
    pub book_stale_ms: i64,
    /// Optional global symbol blacklist across all venues
    #[serde(default)]
    pub ignored_symbols: Vec<String>,
    /// Optional per-venue symbol blacklist (isolates shared vol/grid venues without blocking dedicated pools like Bulk-Arb / HL-Arb)
    #[serde(default)]
    pub ignored_venue_symbols: HashMap<VenueId, Vec<String>>,
    /// Optional path to co-located `perp-vol-rs` venue-ledger.json for exact shared-account PnL isolation
    #[serde(default)]
    pub vol_ledger_path: Option<String>,
}

impl GeneralConfig {
    pub fn ignored_venue_sets(&self) -> HashMap<VenueId, HashSet<String>> {
        self.ignored_venue_symbols
            .iter()
            .map(|(&v, syms)| (v, syms.iter().map(|s| s.to_uppercase()).collect()))
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskConfig {
    /// Minimum free collateral ratio (free / equity) required to open new inventory
    #[serde(default = "default_min_free_margin_ratio")]
    pub min_free_margin_ratio: f64,
    /// Max unhedged net USD exposure per symbol before emergency hedge / halt
    #[serde(default = "default_max_net_exposure_usd")]
    pub max_net_exposure_usd: f64,
    /// Max global unhedged net USD exposure across all symbols before Level-4 halt
    #[serde(default = "default_max_global_exposure_usd")]
    pub max_global_exposure_usd: f64,
    /// Daily realized + MTM stop-loss in USD (positive number, e.g. 30.0 = halt at -$30)
    #[serde(default = "default_daily_loss_limit_usd")]
    pub daily_loss_limit_usd: f64,
    /// Lighter-RH hard order budget per 60s (exchange ceiling is ~40/min)
    #[serde(default = "default_lighter_rpm_hard")]
    pub lighter_rpm_hard: usize,
    /// Reserve this many slots/min exclusively for hedge/reduce orders
    #[serde(default = "default_lighter_rpm_hedge_reserve")]
    pub lighter_rpm_hedge_reserve: usize,
    /// Consecutive hedge failures before symbol pause / halt
    #[serde(default = "default_max_hedge_failures")]
    pub max_hedge_failures: u32,
    /// Auto-pause symbol when rolling 5s markout over last N fills drops below this bps
    #[serde(default = "default_markout_halt_bps")]
    pub markout_halt_bps: f64,
    #[serde(default = "default_markout_min_fills")]
    pub markout_min_fills: usize,
    #[serde(default = "default_symbol_cooldown_sec")]
    pub symbol_cooldown_sec: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MakerStrategyConfig {
    /// Minimum edge (bps) above costs + basis before posting
    #[serde(default = "default_edge_bps")]
    pub default_edge_bps: f64,
    /// Slippage buffer on taker hedge (bps)
    #[serde(default = "default_hedge_slippage_bps")]
    pub hedge_slippage_bps: f64,
    /// Requote when target price differs from resting quote by >= this bps
    #[serde(default = "default_requote_bps")]
    pub requote_bps: f64,
    /// Minimum ms between non-emergency modifies on the same (venue, symbol, side)
    #[serde(default = "default_modify_debounce_ms")]
    pub modify_debounce_ms: u64,
    /// Heartbeat quote max age (sec)
    #[serde(default = "default_max_quote_age_sec")]
    pub max_quote_age_sec: u64,
    /// Fast EWMA half-life for live fair basis tracking (seconds)
    #[serde(default = "default_fast_basis_hl_sec")]
    pub fast_basis_halflife_sec: f64,
    /// Slow EWMA half-life for drift detection (seconds)
    #[serde(default = "default_slow_basis_hl_sec")]
    pub slow_basis_halflife_sec: f64,
    /// Extra bps widen per 1 bps of |fast_basis - slow_basis| trend divergence
    #[serde(default = "default_trend_widen_mult")]
    pub trend_widen_mult: f64,
    /// Volatility widen multiplier (k * rolling stdev bps)
    #[serde(default = "default_vol_widen_k")]
    pub vol_widen_k: f64,
    #[serde(default = "default_vol_widen_cap_bps")]
    pub vol_widen_cap_bps: f64,
    /// Inventory skew scale (bps at 100% cap), ramp floor fraction, and convexity exponent
    #[serde(default = "default_inv_skew_bps")]
    pub inv_skew_bps: f64,
    #[serde(default = "default_inv_floor_frac")]
    pub inv_floor_frac: f64,
    #[serde(default = "default_inv_skew_convexity")]
    pub inv_skew_convexity: f64,
    /// Leader lead-lag toxic jump threshold (bps in 250ms) that triggers one-sided defense
    #[serde(default = "default_toxic_jump_bps")]
    pub toxic_jump_bps: f64,
    /// Defensive widen (bps) applied to the threatened side when toxic jump fires
    #[serde(default = "default_toxic_widen_bps")]
    pub toxic_widen_bps: f64,
    /// Weight [0..1.5] of short-horizon leader impulse injected into fair_mid reservation price
    #[serde(default = "default_leader_alpha_weight")]
    pub leader_alpha_weight: f64,
    /// EWMA half-life (ms) for leader impulse baseline (decays as lagging venues catch up)
    #[serde(default = "default_leader_alpha_halflife_ms")]
    pub leader_alpha_halflife_ms: f64,
    /// Per-side EWMA 1s markout adverse-selection widen multiplier, cap (bps), and idle decay half-life (sec)
    #[serde(default = "default_markout_widen_scale")]
    pub markout_widen_scale: f64,
    #[serde(default = "default_markout_widen_cap_bps")]
    pub markout_widen_cap_bps: f64,
    #[serde(default = "default_markout_idle_halflife_sec")]
    pub markout_idle_halflife_sec: f64,
    /// Holding horizon (hours) for converting hourly funding diff into quote bias
    #[serde(default = "default_funding_horizon_hours")]
    pub funding_horizon_hours: f64,
    /// Minimum net round-trip profit (bps) required by the Entry-Basis hard floor after BOTH entry & exit fees
    #[serde(default = "default_min_roundtrip_profit_bps")]
    pub min_roundtrip_profit_bps: f64,
    /// Cross-venue mutual 250ms jump threshold (bps) triggering 0ms hard-pull for US equities (no Binance leader)
    #[serde(default = "default_equity_jump_pull_bps")]
    pub equity_jump_pull_bps: f64,
    /// US equity extended-hours edge multiplier & size scale
    #[serde(default = "default_ext_edge_mult")]
    pub equity_extended_edge_mult: f64,
    #[serde(default = "default_ext_size_mult")]
    pub equity_extended_size_mult: f64,
    /// During thin US equity extended hours (pre-market / after-hours): true => only Entry-Basis reduce-only unwinds
    #[serde(default = "default_true")]
    pub equity_extended_reduce_only: bool,
    /// During US equity closed/weekend hours: true => only reduce-only quotes
    #[serde(default = "default_true")]
    pub equity_closed_reduce_only: bool,
    /// Max time (ms) sub-minimum dust waits before being flushed if possible
    #[serde(default = "default_dust_flush_ms")]
    pub dust_flush_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryConfig {
    #[serde(default = "default_log_dir")]
    pub log_dir: String,
    #[serde(default = "default_metrics_bind")]
    pub metrics_bind: String,
    #[serde(default)]
    pub telegram_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SymbolConfig {
    pub symbol: String,
    pub asset_class: AssetClass,
    pub enabled: bool,
    /// Maker venues where post-only ALO quotes are posted (e.g. [arcus] or [arcus, entropy-io])
    pub maker_venues: Vec<VenueId>,
    /// Primary taker hedge venue (typically lighter-rh)
    pub primary_hedge: VenueId,
    /// Optional fallback hedge venue (e.g. entropy-io for US equities if lighter-rh is throttled)
    pub fallback_hedge: Option<VenueId>,
    /// Optional read-only fastest leader venue for toxic-flow defense (e.g. hl-main for crypto)
    pub leader_venue: Option<VenueId>,
    /// Per-side quote notional in USD
    pub quote_notional_usd: f64,
    /// Max absolute inventory notional per venue for this symbol
    pub max_position_usd: f64,
    /// Optional per-symbol edge override (bps)
    pub edge_bps: Option<f64>,
    /// When true, strictly forbid new openings on this symbol; only allow Entry-Basis-protected reduce-only unwinds
    #[serde(default)]
    pub reduce_only: bool,
    /// Optional venue symbol overrides (e.g. if Lighter-RH uses a different ticker)
    #[serde(default)]
    pub lighter_symbol: Option<String>,
    #[serde(default)]
    pub arcus_symbol: Option<String>,
    #[serde(default)]
    pub entropy_symbol: Option<String>,
    #[serde(default)]
    pub popdex_symbol: Option<String>,
    #[serde(default)]
    pub bulk_symbol: Option<String>,
    #[serde(default)]
    pub backpack_symbol: Option<String>,
    #[serde(default)]
    pub ondo_symbol: Option<String>,
    #[serde(default)]
    pub xyz_symbol: Option<String>,
}

fn default_lighter_so() -> String { "vendor/lighter/lighter-signer-linux-amd64.so".into() }
fn default_reconcile_sec() -> u64 { 15 }
fn default_reconcile_grace_sec() -> u64 { 5 }
fn default_funding_poll_sec() -> u64 { 30 }
fn default_book_stale_ms() -> i64 { 4000 }
fn default_min_free_margin_ratio() -> f64 { 0.25 }
fn default_max_net_exposure_usd() -> f64 { 120.0 }
fn default_max_global_exposure_usd() -> f64 { 250.0 }
fn default_daily_loss_limit_usd() -> f64 { 25.0 }
fn default_lighter_rpm_hard() -> usize { 34 }
fn default_lighter_rpm_hedge_reserve() -> usize { 12 }
fn default_max_hedge_failures() -> u32 { 3 }
fn default_markout_halt_bps() -> f64 { -4.0 }
fn default_markout_min_fills() -> usize { 15 }
fn default_symbol_cooldown_sec() -> u64 { 300 }
fn default_edge_bps() -> f64 { 2.0 }
fn default_hedge_slippage_bps() -> f64 { 15.0 }
fn default_requote_bps() -> f64 { 0.8 }
fn default_modify_debounce_ms() -> u64 { 40 }
fn default_max_quote_age_sec() -> u64 { 30 }
fn default_fast_basis_hl_sec() -> f64 { 600.0 }
fn default_slow_basis_hl_sec() -> f64 { 14400.0 }
fn default_trend_widen_mult() -> f64 { 0.5 }
fn default_vol_widen_k() -> f64 { 1.5 }
fn default_vol_widen_cap_bps() -> f64 { 12.0 }
fn default_inv_skew_bps() -> f64 { 8.0 }
fn default_inv_floor_frac() -> f64 { 0.35 }
fn default_inv_skew_convexity() -> f64 { 1.5 }
fn default_toxic_jump_bps() -> f64 { 1.5 }
fn default_toxic_widen_bps() -> f64 { 6.0 }
fn default_leader_alpha_weight() -> f64 { 0.75 }
fn default_leader_alpha_halflife_ms() -> f64 { 400.0 }
fn default_markout_widen_scale() -> f64 { 0.6 }
fn default_markout_widen_cap_bps() -> f64 { 10.0 }
fn default_markout_idle_halflife_sec() -> f64 { 600.0 }
fn default_funding_horizon_hours() -> f64 { 4.0 }
fn default_min_roundtrip_profit_bps() -> f64 { 2.0 }
fn default_equity_jump_pull_bps() -> f64 { 4.0 }
fn default_ext_edge_mult() -> f64 { 1.8 }
fn default_ext_size_mult() -> f64 { 0.5 }
fn default_true() -> bool { true }
fn default_dust_flush_ms() -> u64 { 3000 }
fn default_carry_rebalance_sec() -> u64 { 300 }
fn default_carry_max_positions() -> usize { 4 }
fn default_carry_notional_usd() -> f64 { 180.0 }
fn default_carry_high_apr_threshold() -> f64 { 60.0 }
fn default_carry_low_apr_threshold() -> f64 { 30.0 }
fn default_carry_auto_max_crypto() -> usize { 55 }
fn default_carry_auto_max_equity() -> usize { 15 }
fn default_carry_auto_min_vol() -> f64 { 100_000.0 }
fn default_carry_maker_wait_secs() -> u64 { 25 }
fn default_carry_maker_requote_secs() -> u64 { 8 }
fn default_carry_maker_leader_toxic_pull_bps() -> f64 { 3.0 }
fn default_carry_maker_leader_chase_bps() -> f64 { 5.0 }
fn default_carry_maker_toxic_settle_ms() -> u64 { 800 }
fn default_carry_maker_open_fallback_buf() -> f64 { 3.0 }
fn default_carry_min_entry_apr() -> f64 { 20.0 }
fn default_carry_min_hist_apr() -> f64 { 15.0 }
fn default_carry_exit_apr() -> f64 { 6.0 }
fn default_carry_flip_exit_apr() -> f64 { -10.0 }
fn default_carry_min_hold_hours() -> f64 { 8.0 }
fn default_carry_max_adverse_basis_bps() -> f64 { 15.0 }
fn default_carry_max_payback_hours() -> f64 { 48.0 }
fn default_carry_min_vol_usd() -> f64 { 100_000.0 }
fn default_carry_max_leg_spread_bps() -> f64 { 15.0 }
fn default_carry_slippage_bps() -> f64 { 35.0 }
fn default_carry_entry_spacing_sec() -> u64 { 12 }
fn default_carry_tp_basis_bps() -> f64 { 25.0 }
fn default_carry_emergency_margin_ratio() -> f64 { 0.22 }
fn default_carry_max_adverse_move_pct() -> f64 { 45.0 }
fn default_carry_min_liq_dist_pct() -> f64 { 45.0 }
fn default_carry_basis_entry_min_net_bps() -> f64 { 12.0 }
fn default_carry_basis_entry_min_live_apr() -> f64 { 5.0 }
fn default_carry_capital_balance_bonus_apr() -> f64 { 8.0 }
fn default_carry_min_scaled_notional_usd() -> f64 { 100.0 }
fn default_carry_bleeding_leg_warn_apr() -> f64 { 40.0 }
fn default_carry_deep_bleeding_leg_apr() -> f64 { 50.0 }
fn default_carry_bleeding_min_spread_ratio() -> f64 { 0.60 }
fn default_carry_max_bleeding_leg_apr() -> f64 { 120.0 }
fn default_carry_gross_funding_warn_apr() -> f64 { 160.0 }
fn default_carry_severe_flip_exit_apr() -> f64 { -30.0 }
fn default_carry_severe_flip_min_streak() -> u32 { 12 }
fn default_carry_zombie_min_hours() -> f64 { 24.0 }
fn default_carry_zombie_min_streak() -> u32 { 72 }
fn default_carry_low_apr_tp_min_streak() -> u32 { 6 }
fn default_carry_low_apr_tp_min_hold_hours() -> f64 { 4.0 }
fn default_carry_low_apr_tp_min_net_basis_bps() -> f64 { 4.0 }
fn default_carry_low_apr_tp_harvest_min_hours() -> f64 { 12.0 }
fn default_carry_low_apr_tp_min_total_net_bps() -> f64 { 8.0 }
fn default_carry_high_apr_max_adverse_basis() -> f64 { 3.5 }
fn default_carry_idle_pool_max_adverse_basis() -> f64 { 4.0 }
fn default_carry_maker_skip_cooldown_streak() -> u32 { 3 }
fn default_carry_maker_skip_cooldown_secs() -> u64 { 900 }
fn default_carry_max_default_rt_fee_bps() -> f64 { 10.0 }
fn default_basis_observe_interval_ms() -> u64 { 1000 }
fn default_basis_history_hours() -> Vec<u64> { vec![6, 24, 72] }
fn default_basis_forecast_minutes() -> u64 { 60 }
fn default_basis_entry_eval_hold_hours() -> f64 { 24.0 }
fn default_basis_exit_sizes_pct() -> Vec<u8> { vec![100, 50, 25] }
fn default_basis_exit_tp_thresholds_bps() -> Vec<f64> { vec![5.0, 15.0] }
fn default_basis_exit_error_buffer_bps() -> f64 { 2.0 }
fn default_basis_max_exit_impact_bps() -> f64 { 12.0 }
fn default_basis_max_leg_skew_ms() -> i64 { 5_000 }
fn default_basis_fx_stale_ms() -> i64 { 120_000 }
fn default_basis_min_history_samples() -> usize { 24 }
fn default_basis_quote_queue_capacity() -> usize { 512 }
fn default_basis_event_log_file() -> String { "basis_events.jsonl".into() }
fn default_basis_ledger_log_file() -> String { "basis_ledger.jsonl".into() }
fn default_basis_history_file() -> String { "basis_history.json".into() }
fn default_basis_candidate_history_limit() -> usize { 20 }
fn default_basis_depth_levels_recorded() -> usize { 10 }
fn default_basis_live_exit_min_threshold_bps() -> f64 { 10.0 }
fn default_basis_live_exit_confirm_secs() -> u64 { 3 }
fn default_basis_live_exit_retry_cooldown_sec() -> u64 { 90 }
fn default_basis_live_exit_reopen_cooldown_sec() -> u64 { 1800 }
fn default_basis_live_exit_max_per_hour() -> u32 { 6 }
fn default_log_dir() -> String { "logs".into() }
fn default_metrics_bind() -> String { "127.0.0.1:9100".into() }
