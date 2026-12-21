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
    /// Curated liquid Carry universe (strictly disjoint from Mode B & ignored_symbols)
    #[serde(default)]
    pub candidates: Vec<CarryCandidateConfig>,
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
            maker_fallback_to_taker_on_close: true,
            maker_open_taker_fallback_buffer_bps: default_carry_maker_open_fallback_buf(),
            min_entry_apr_pct: default_carry_min_entry_apr(),
            min_hist_apr_pct: default_carry_min_hist_apr(),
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
fn default_log_dir() -> String { "logs".into() }
fn default_metrics_bind() -> String { "127.0.0.1:9100".into() }
