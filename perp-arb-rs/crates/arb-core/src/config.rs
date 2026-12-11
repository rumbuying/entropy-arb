use crate::types::{AssetClass, VenueId};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BotConfig {
    pub general: GeneralConfig,
    pub risk: RiskConfig,
    pub maker: MakerStrategyConfig,
    pub telemetry: TelemetryConfig,
    pub symbols: Vec<SymbolConfig>,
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
    /// Optional symbol blacklist (e.g. symbols with pre-existing manual positions like NEAR)
    #[serde(default)]
    pub ignored_symbols: Vec<String>,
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
fn default_log_dir() -> String { "logs".into() }
fn default_metrics_bind() -> String { "127.0.0.1:9100".into() }
