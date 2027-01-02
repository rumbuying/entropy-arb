use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VenueId {
    Bulk,
    Hyperliquid,
    Lighter,
    LighterRh,
    Arcus,
    Ondo,
    Sim,
}

impl VenueId {
    pub fn as_str(&self) -> &'static str {
        match self {
            VenueId::Bulk => "bulk",
            VenueId::Hyperliquid => "hyperliquid",
            VenueId::Lighter => "lighter",
            VenueId::LighterRh => "lighter_rh",
            VenueId::Arcus => "arcus",
            VenueId::Ondo => "ondo",
            VenueId::Sim => "sim",
        }
    }

    pub fn supports_native_stop(&self) -> bool {
        matches!(self, VenueId::Bulk | VenueId::Hyperliquid | VenueId::Sim)
    }

    pub fn is_hyperliquid(&self) -> bool {
        matches!(self, VenueId::Hyperliquid)
    }
}

impl fmt::Display for VenueId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for VenueId {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "bulk" => Ok(VenueId::Bulk),
            "hl" | "hyperliquid" => Ok(VenueId::Hyperliquid),
            "lighter" => Ok(VenueId::Lighter),
            "lighter-rh" | "lighter_rh" => Ok(VenueId::LighterRh),
            "arcus" => Ok(VenueId::Arcus),
            "ondo" => Ok(VenueId::Ondo),
            "sim" | "simulation" => Ok(VenueId::Sim),
            other => Err(format!("unknown venue: {other}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Buy,
    Sell,
}

impl Side {
    pub fn opposite(self) -> Self {
        match self {
            Side::Buy => Side::Sell,
            Side::Sell => Side::Buy,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Side::Buy => "buy",
            Side::Sell => "sell",
        }
    }
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GridDirection {
    Long,
    Short,
    Neutral,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GridSpacing {
    Arithmetic,
    Geometric,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderPolicy {
    PostOnly,
    Gtc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopMode {
    None,
    SoftStop,
    NativeStop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutOfRangeMode {
    Hold,
    TrailingUp,
    TrailingDown,
    TrailingBoth,
    StopFlat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DriftPolicy {
    Adopt,
    HoldEntriesAlert,
}

impl Default for DriftPolicy {
    fn default() -> Self {
        DriftPolicy::Adopt
    }
}

/// 5-state self-healing lifecycle (NO terminal NEEDS_ATTENTION sink!)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum GridStatus {
    Running,
    Degraded,
    HoldingOnly,
    Paused,
    Stopped,
}

impl GridStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            GridStatus::Running => "RUNNING",
            GridStatus::Degraded => "DEGRADED",
            GridStatus::HoldingOnly => "HOLDING_ONLY",
            GridStatus::Paused => "PAUSED",
            GridStatus::Stopped => "STOPPED",
        }
    }

    pub fn is_active(self) -> bool {
        matches!(
            self,
            GridStatus::Running | GridStatus::Degraded | GridStatus::HoldingOnly
        )
    }
}

impl FromStr for GridStatus {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_uppercase().as_str() {
            "RUNNING" => Ok(GridStatus::Running),
            "DEGRADED" => Ok(GridStatus::Degraded),
            "HOLDING_ONLY" => Ok(GridStatus::HoldingOnly),
            "PAUSED" => Ok(GridStatus::Paused),
            "STOPPED" => Ok(GridStatus::Stopped),
            other => Err(format!("unknown status: {other}")),
        }
    }
}

fn default_margin_buffer_pct() -> f64 {
    12.0
}
fn default_soft_stop_confirm_secs() -> u64 {
    10
}
fn default_min_free_margin_usd() -> f64 {
    20.0
}
fn default_min_liq_distance_pct() -> f64 {
    10.0
}

fn default_unstuck_budget_pct() -> f64 {
    50.0
}
fn default_unstuck_loss_cap_pct() -> f64 {
    3.0
}
fn default_unstuck_cooldown_secs() -> u64 {
    1800
}
fn default_adx_pause_threshold() -> f64 {
    30.0
}
fn default_flash_drop_pause_pct() -> f64 {
    3.0
}
fn default_inventory_skew_factor() -> f64 {
    0.5
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LotEntry {
    pub price: f64,
    pub qty: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GridConfig {
    pub id: String,
    pub name: String,
    pub venue: VenueId,
    pub symbol: String,
    pub direction: GridDirection,
    pub spacing: GridSpacing,
    pub lower_price: f64,
    pub upper_price: f64,
    pub grid_count: usize,
    pub total_margin_usd: f64,
    #[serde(default = "default_margin_buffer_pct")]
    pub margin_buffer_pct: f64,
    pub leverage: u32,
    /// Optional explicit per-grid base qty; when None, derived from total_margin_usd & buffer.
    #[serde(default)]
    pub qty_per_grid: Option<f64>,
    pub policy: OrderPolicy,
    pub stop_mode: StopMode,
    #[serde(default)]
    pub stop_lower_price: Option<f64>,
    #[serde(default)]
    pub stop_upper_price: Option<f64>,
    #[serde(default = "default_soft_stop_confirm_secs")]
    pub soft_stop_confirm_secs: u64,
    pub out_of_range: OutOfRangeMode,
    #[serde(default)]
    pub trailing_step_limit: Option<u32>,
    #[serde(default = "default_min_free_margin_usd")]
    pub min_free_margin_usd: f64,
    #[serde(default = "default_min_liq_distance_pct")]
    pub min_liq_distance_pct: f64,
    #[serde(default)]
    pub drift_policy: DriftPolicy,
    #[serde(default)]
    pub adopt_existing_position: bool,
    /// Optional active-order window per side (keeps nearest K orders on book for huge grids / tight rate limits).
    #[serde(default)]
    pub max_active_orders_per_side: Option<usize>,
    /// #2 Funding-aware guard: pause new adverse entries when annualized funding against our side exceeds this %
    #[serde(default)]
    pub max_adverse_funding_apr: Option<f64>,
    /// #3 Passivbot-style Auto-Unstuck: slowly trim stuck underwater inventory funded by realized grid profit pool
    #[serde(default)]
    pub unstuck_enabled: bool,
    #[serde(default = "default_unstuck_budget_pct")]
    pub unstuck_budget_pct: f64,
    #[serde(default = "default_unstuck_loss_cap_pct")]
    pub unstuck_loss_cap_pct: f64,
    #[serde(default = "default_unstuck_cooldown_secs")]
    pub unstuck_cooldown_secs: u64,
    /// #4/#6 Trend & flash-drop knife-catching filter
    #[serde(default)]
    pub trend_pause_enabled: bool,
    #[serde(default = "default_adx_pause_threshold")]
    pub adx_pause_threshold: f64,
    #[serde(default = "default_flash_drop_pause_pct")]
    pub flash_drop_pause_pct: f64,
    /// #5 Inventory skew: progressively reduce adverse entry size & widen spacing as inventory fills up
    #[serde(default)]
    pub inventory_skew_enabled: bool,
    #[serde(default = "default_inventory_skew_factor")]
    pub inventory_skew_factor: f64,
    /// #8 Optional trailing take-profit pullback % when price breaks favorably beyond upper/lower bound
    #[serde(default)]
    pub trailing_tp_pct: Option<f64>,
    /// Scheme 1 cross-venue dynamic perp overlay configuration (Phase 1: Off / Shadow; Live reserved)
    #[serde(default)]
    pub overlay: OverlayConfig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayMode {
    Off,
    Shadow,
    Live,
}

impl Default for OverlayMode {
    fn default() -> Self {
        OverlayMode::Off
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum OverlayPhase {
    Off,
    IdleDeadzone,
    CarryBase,
    ProtectiveHedge,
    BreakoutFollow,
    ConflictBlocked,
}

impl Default for OverlayPhase {
    fn default() -> Self {
        OverlayPhase::Off
    }
}

impl OverlayPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            OverlayPhase::Off => "OFF",
            OverlayPhase::IdleDeadzone => "IDLE_DEADZONE",
            OverlayPhase::CarryBase => "CARRY_BASE",
            OverlayPhase::ProtectiveHedge => "PROTECTIVE_HEDGE",
            OverlayPhase::BreakoutFollow => "BREAKOUT_FOLLOW",
            OverlayPhase::ConflictBlocked => "CONFLICT_BLOCKED",
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            OverlayPhase::Off => "未开启",
            OverlayPhase::IdleDeadzone => "震荡免对冲死区",
            OverlayPhase::CarryBase => "跨所正费率底仓",
            OverlayPhase::ProtectiveHedge => "重仓破位保护对冲",
            OverlayPhase::BreakoutFollow => "利润补贴顺势突破",
            OverlayPhase::ConflictBlocked => "跨引擎冲突拦截",
        }
    }
}

fn default_true_flag() -> bool {
    true
}
fn default_overlay_deadzone_inv() -> f64 {
    0.42
}
fn default_overlay_max_hedge() -> f64 {
    0.85
}
fn default_overlay_hysteresis() -> f64 {
    0.18
}
fn default_overlay_carry_min_apr() -> f64 {
    10.0
}
fn default_overlay_carry_ratio() -> f64 {
    0.18
}
fn default_overlay_breakout_max_inv() -> f64 {
    0.15
}
fn default_overlay_breakout_min_er() -> f64 {
    0.22
}
fn default_overlay_breakout_base_pct() -> f64 {
    0.45
}
fn default_overlay_breakout_profit_mult() -> f64 {
    0.60
}
fn default_overlay_breakout_cap_pct() -> f64 {
    0.85
}
fn default_overlay_breakout_trail_pct() -> f64 {
    8.5
}
fn default_overlay_leverage() -> u32 {
    5
}
fn default_overlay_slippage_bps() -> f64 {
    45.0
}
fn default_overlay_rebalance_cooldown_secs() -> u64 {
    60
}
fn default_overlay_oor_confirm_pct() -> f64 {
    1.5
}

/// Scheme 1: Isolated cross-venue dynamic perp overlay with 3 independent toggles:
/// 1) Heavy-inventory + slow-trend protective opposite perp (Synthetic Put)
/// 2) Cross-venue positive funding spread carry base
/// 3) Profit-funded favorable trend breakout follow perp
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayConfig {
    #[serde(default)]
    pub mode: OverlayMode,
    /// Target isolated venue for the overlay perp leg (e.g. Hyperliquid / Lighter / Arcus)
    #[serde(default)]
    pub venue: Option<VenueId>,
    /// Optional explicit symbol on `venue` (auto-resolved by base asset when None)
    #[serde(default)]
    pub symbol: Option<String>,
    /// Dedicated isolated margin budget for the overlay leg (0 = auto 15% of grid total_margin_usd)
    #[serde(default)]
    pub margin_budget_usd: f64,
    /// Sub-toggle #1: Downside heavy-inventory + trend protective hedge
    #[serde(default = "default_true_flag")]
    pub protective_hedge_enabled: bool,
    /// Inventory utilization below which protective hedge stays 0 (default 0.42 = 42%)
    #[serde(default = "default_overlay_deadzone_inv")]
    pub deadzone_inv_ratio: f64,
    /// Max protective hedge as fraction of currently held grid notional (default 0.85)
    #[serde(default = "default_overlay_max_hedge")]
    pub max_hedge_ratio: f64,
    /// Rebalance hysteresis band as fraction of max grid notional (default 0.18 = 18%)
    #[serde(default = "default_overlay_hysteresis")]
    pub hysteresis_pct: f64,
    /// Sub-toggle #2: Cross-venue positive funding carry base
    #[serde(default = "default_true_flag")]
    pub carry_base_enabled: bool,
    /// Minimum annualized funding spread (% APR) in favor of the opposite perp leg to hold carry base
    #[serde(default = "default_overlay_carry_min_apr")]
    pub carry_min_spread_apr: f64,
    /// Carry base notional as fraction of max grid notional (default 0.18)
    #[serde(default = "default_overlay_carry_ratio")]
    pub carry_base_ratio: f64,
    /// Sub-toggle #3: Profit-funded breakout follow leg
    #[serde(default = "default_true_flag")]
    pub breakout_follow_enabled: bool,
    /// Max inventory ratio allowed to trigger favorable breakout follow (default 0.15 = grid mostly sold out)
    #[serde(default = "default_overlay_breakout_max_inv")]
    pub breakout_max_inv_ratio: f64,
    /// Minimum 7d Kaufman Efficiency Ratio required for trend breakout (default 0.22)
    #[serde(default = "default_overlay_breakout_min_er")]
    pub breakout_min_er: f64,
    /// Base breakout notional as fraction of total combined capital (default 0.45)
    #[serde(default = "default_overlay_breakout_base_pct")]
    pub breakout_base_notional_pct: f64,
    /// Realized grid profit multiplier added to breakout notional (default 0.60)
    #[serde(default = "default_overlay_breakout_profit_mult")]
    pub breakout_profit_mult: f64,
    /// Cap on breakout notional as fraction of total combined capital (default 0.85)
    #[serde(default = "default_overlay_breakout_cap_pct")]
    pub breakout_cap_notional_pct: f64,
    /// Trailing stop pullback % from breakout peak/trough (default 8.5%)
    #[serde(default = "default_overlay_breakout_trail_pct")]
    pub breakout_trail_stop_pct: f64,
    /// Isolated leverage used for Live overlay execution on `overlay.venue` (default 5x, clamped 1..=10)
    #[serde(default = "default_overlay_leverage")]
    pub leverage: u32,
    /// Maximum IOC execution slippage guard in bps for Live overlay orders (default 45 bps)
    #[serde(default = "default_overlay_slippage_bps")]
    pub max_slippage_bps: f64,
    /// Minimum cooldown seconds between non-emergency Live overlay rebalances (default 60s)
    #[serde(default = "default_overlay_rebalance_cooldown_secs")]
    pub rebalance_cooldown_secs: u64,
    /// Confirmation buffer % beyond grid lower/upper bound before true out-of-range protection fires (default 1.5%)
    #[serde(default = "default_overlay_oor_confirm_pct")]
    pub oor_confirm_pct: f64,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            mode: OverlayMode::Off,
            venue: None,
            symbol: None,
            margin_budget_usd: 0.0,
            protective_hedge_enabled: true,
            deadzone_inv_ratio: default_overlay_deadzone_inv(),
            max_hedge_ratio: default_overlay_max_hedge(),
            hysteresis_pct: default_overlay_hysteresis(),
            carry_base_enabled: true,
            carry_min_spread_apr: default_overlay_carry_min_apr(),
            carry_base_ratio: default_overlay_carry_ratio(),
            breakout_follow_enabled: true,
            breakout_max_inv_ratio: default_overlay_breakout_max_inv(),
            breakout_min_er: default_overlay_breakout_min_er(),
            breakout_base_notional_pct: default_overlay_breakout_base_pct(),
            breakout_profit_mult: default_overlay_breakout_profit_mult(),
            breakout_cap_notional_pct: default_overlay_breakout_cap_pct(),
            breakout_trail_stop_pct: default_overlay_breakout_trail_pct(),
            leverage: default_overlay_leverage(),
            max_slippage_bps: default_overlay_slippage_bps(),
            rebalance_cooldown_secs: default_overlay_rebalance_cooldown_secs(),
            oor_confirm_pct: default_overlay_oor_confirm_pct(),
        }
    }
}

impl OverlayConfig {
    pub fn effective_margin_budget(&self, grid_margin_usd: f64) -> f64 {
        if self.margin_budget_usd > 0.0 && self.margin_budget_usd.is_finite() {
            self.margin_budget_usd
        } else {
            (grid_margin_usd * 0.15).max(10.0)
        }
    }
}

/// Persisted runtime state for the Scheme 1 overlay leg (shadow simulation & signal tracking).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OverlayRuntimeState {
    #[serde(default)]
    pub phase: OverlayPhase,
    /// Signed base quantity (>0 long, <0 short) held in shadow simulation
    #[serde(default)]
    pub shadow_qty: f64,
    #[serde(default)]
    pub shadow_avg_entry: f64,
    #[serde(default)]
    pub shadow_notional_usd: f64,
    #[serde(default)]
    pub shadow_realized_pnl_usd: f64,
    #[serde(default)]
    pub shadow_unrealized_pnl_usd: f64,
    #[serde(default)]
    pub shadow_funding_usd: f64,
    #[serde(default)]
    pub shadow_fees_usd: f64,
    #[serde(default)]
    pub shadow_trades: u64,
    #[serde(default)]
    pub breakout_peak_px: f64,
    #[serde(default)]
    pub target_notional_usd: f64,
    #[serde(default)]
    pub inv_ratio: f64,
    #[serde(default)]
    pub last_reason: String,
    #[serde(default)]
    pub conflict_reason: Option<String>,
    #[serde(default)]
    pub overlay_venue_has_creds: bool,
    #[serde(default)]
    pub resolved_symbol: Option<String>,
    #[serde(default)]
    pub grid_funding_apr_pct: Option<f64>,
    #[serde(default)]
    pub overlay_funding_apr_pct: Option<f64>,
    #[serde(default)]
    pub funding_spread_apr_pct: Option<f64>,
    #[serde(default)]
    pub last_eval_ts: i64,
    #[serde(default)]
    pub last_funding_ts: i64,
    /// Actual live signed base qty held on `overlay.venue` when running in `OverlayMode::Live`
    #[serde(default)]
    pub live_qty: f64,
    #[serde(default)]
    pub live_avg_entry: f64,
    #[serde(default)]
    pub live_notional_usd: f64,
    #[serde(default)]
    pub live_realized_pnl_usd: f64,
    #[serde(default)]
    pub live_unrealized_pnl_usd: f64,
    #[serde(default)]
    pub live_funding_usd: f64,
    #[serde(default)]
    pub live_fees_usd: f64,
    #[serde(default)]
    pub live_trades: u64,
    #[serde(default)]
    pub live_liq_price: Option<f64>,
    /// True once this grid owns an open live overlay position on `(overlay.venue, resolved_symbol)`
    #[serde(default)]
    pub live_adopted: bool,
    #[serde(default)]
    pub last_live_exec_ts: i64,
    #[serde(default)]
    pub last_exec_error: Option<String>,
    /// True when protective adverse-trend state recommends pausing new main-grid knife-catching entries
    #[serde(default)]
    pub suggest_pause_grid_entries: bool,
    /// Set when a previous live overlay leg could not be confirmed flat (stop_grid / adjust_grid).
    /// Persisted in SQLite so retries survive restarts and pause any new overlay leg until confirmed flat!
    #[serde(default)]
    pub pending_flatten_venue: Option<VenueId>,
    #[serde(default)]
    pub pending_flatten_symbol: Option<String>,
    #[serde(default)]
    pub pending_flatten_reason: Option<String>,
}

impl OverlayRuntimeState {
    pub fn has_pending_flatten(&self) -> bool {
        self.pending_flatten_venue.is_some() && self.pending_flatten_symbol.is_some()
    }

    pub fn shadow_net_pnl_usd(&self) -> f64 {
        self.shadow_realized_pnl_usd + self.shadow_unrealized_pnl_usd + self.shadow_funding_usd
            - self.shadow_fees_usd
    }

    pub fn live_net_pnl_usd(&self) -> f64 {
        self.live_realized_pnl_usd + self.live_unrealized_pnl_usd + self.live_funding_usd
            - self.live_fees_usd
    }

    pub fn active_net_pnl_usd(&self, mode: OverlayMode) -> f64 {
        match mode {
            OverlayMode::Live => self.live_net_pnl_usd(),
            OverlayMode::Shadow => self.shadow_net_pnl_usd(),
            OverlayMode::Off => 0.0,
        }
    }
}

impl Default for GridConfig {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            venue: VenueId::Sim,
            symbol: String::new(),
            direction: GridDirection::Long,
            spacing: GridSpacing::Geometric,
            lower_price: 0.0,
            upper_price: 0.0,
            grid_count: 10,
            total_margin_usd: 100.0,
            margin_buffer_pct: default_margin_buffer_pct(),
            leverage: 5,
            qty_per_grid: None,
            policy: OrderPolicy::PostOnly,
            stop_mode: StopMode::None,
            stop_lower_price: None,
            stop_upper_price: None,
            soft_stop_confirm_secs: default_soft_stop_confirm_secs(),
            out_of_range: OutOfRangeMode::Hold,
            trailing_step_limit: None,
            min_free_margin_usd: default_min_free_margin_usd(),
            min_liq_distance_pct: default_min_liq_distance_pct(),
            drift_policy: DriftPolicy::Adopt,
            adopt_existing_position: false,
            max_active_orders_per_side: None,
            max_adverse_funding_apr: None,
            unstuck_enabled: false,
            unstuck_budget_pct: default_unstuck_budget_pct(),
            unstuck_loss_cap_pct: default_unstuck_loss_cap_pct(),
            unstuck_cooldown_secs: default_unstuck_cooldown_secs(),
            trend_pause_enabled: false,
            adx_pause_threshold: default_adx_pause_threshold(),
            flash_drop_pause_pct: default_flash_drop_pause_pct(),
            inventory_skew_enabled: false,
            inventory_skew_factor: default_inventory_skew_factor(),
            trailing_tp_pct: None,
            overlay: OverlayConfig::default(),
        }
    }
}

/// Schema version of persisted `GridRecord` lot/PnL accounting (`2` = LIFO grid pairing + stop-loss split).
pub const ACCOUNTING_VERSION_LIFO_V2: u32 = 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GridRecord {
    pub config: GridConfig,
    pub status: GridStatus,
    pub status_reason: Option<String>,
    pub effective_qty_per_grid: f64,
    pub trailing_shifts_done: u32,
    /// Total realized PnL (`grid_profit_usd + non_grid_realized_pnl_usd`)
    pub realized_pnl_usd: f64,
    /// Realized profit strictly from matched grid pairing cycles (LIFO adjacent-grid pairing)
    #[serde(default)]
    pub grid_profit_usd: f64,
    /// Realized PnL from non-grid exits (stop-loss, full flatten, auto-unstuck taker/bulk closes)
    #[serde(default)]
    pub non_grid_realized_pnl_usd: f64,
    pub total_fees_usd: f64,
    pub total_funding_usd: f64,
    pub completed_cycles: u64,
    /// Persisted sticky anchor grid level for 100% deterministic restart continuity
    #[serde(default)]
    pub anchor_level: Option<usize>,
    /// Open-lot stack for exact LIFO grid-pairing realized & unrealized PnL accounting
    #[serde(default)]
    pub open_lots: Vec<LotEntry>,
    /// Persisted accounting version (`0` = legacy FIFO, `2` = LIFO v2 with grid/non-grid split)
    #[serde(default)]
    pub accounting_version: u32,
    /// Cumulative realized loss spent on Auto-Unstuck trims
    #[serde(default)]
    pub unstuck_realized_loss_usd: f64,
    /// Persisted Scheme 1 dynamic overlay runtime/shadow state
    #[serde(default)]
    pub overlay_state: OverlayRuntimeState,
    pub created_ts: i64,
    pub updated_ts: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstrumentSpec {
    pub venue: VenueId,
    pub symbol: String,
    pub base_asset: String,
    pub quote_asset: String,
    pub tick_size: f64,
    pub qty_step: f64,
    pub price_decimals: u32,
    pub size_decimals: u32,
    pub min_qty: f64,
    pub min_notional: f64,
    pub max_leverage: u32,
    pub maker_fee_bps: f64,
    pub taker_fee_bps: f64,
    /// Venue-specific internal numeric market ID (HL asset id, Arcus marketId, Lighter market_id)
    pub market_id: i64,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct MarketBbo {
    pub bid: f64,
    pub ask: f64,
    pub mark: f64,
    pub ts_ms: i64,
}

impl MarketBbo {
    pub fn mid(&self) -> f64 {
        if self.bid > 0.0 && self.ask > 0.0 {
            (self.bid + self.ask) * 0.5
        } else if self.mark > 0.0 {
            self.mark
        } else {
            self.bid.max(self.ask)
        }
    }

    pub fn reference_price(&self) -> f64 {
        if self.mark > 0.0 {
            self.mark
        } else {
            self.mid()
        }
    }

    pub fn is_valid(&self) -> bool {
        self.reference_price() > 0.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExchangeOrder {
    pub venue: VenueId,
    pub symbol: String,
    pub order_id: String,
    pub client_order_id: Option<String>,
    pub side: Side,
    pub price: f64,
    pub qty: f64,
    pub filled_qty: f64,
    pub reduce_only: bool,
    pub is_stop: bool,
    pub trigger_price: Option<f64>,
    pub status: String,
    pub ts_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FillEvent {
    pub venue: VenueId,
    pub symbol: String,
    pub fill_id: String,
    pub order_id: String,
    pub client_order_id: Option<String>,
    pub side: Side,
    pub price: f64,
    pub qty: f64,
    pub fee_usd: f64,
    pub is_maker: bool,
    pub ts_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FundingEvent {
    pub venue: VenueId,
    pub symbol: String,
    pub payment_id: String,
    /// Positive = received, negative = paid
    pub amount_usd: f64,
    pub ts_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PositionSnapshot {
    pub symbol: String,
    /// Signed base qty (>0 long, <0 short)
    pub qty: f64,
    pub entry_price: f64,
    pub mark_price: f64,
    pub unrealized_pnl: f64,
    pub liquidation_price: Option<f64>,
    pub leverage: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AccountSnapshot {
    pub venue: VenueId,
    pub equity_usd: f64,
    pub free_margin_usd: f64,
    pub margin_used_usd: f64,
    pub positions: HashMap<String, PositionSnapshot>,
    pub ts_ms: i64,
}

impl Default for VenueId {
    fn default() -> Self {
        VenueId::Sim
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesiredOrder {
    pub level_index: usize,
    pub side: Side,
    pub price: f64,
    pub qty: f64,
    pub reduce_only: bool,
    pub suppressed_by_bbo: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GridPreview {
    pub valid: bool,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
    pub levels: Vec<f64>,
    pub qty_per_grid: f64,
    pub max_position_qty: f64,
    pub max_notional_usd: f64,
    pub required_initial_margin_usd: f64,
    pub adverse_drawdown_usd: f64,
    pub effective_margin_budget_usd: f64,
    pub est_liquidation_price: Option<f64>,
    pub est_liq_distance_pct: Option<f64>,
    pub profit_per_grid_gross_pct: f64,
    pub profit_per_grid_net_pct: f64,
    pub reference_price: f64,
    #[serde(default)]
    pub live_funding_apr_pct: Option<f64>,
    #[serde(default)]
    pub est_daily_funding_usd: Option<f64>,
    #[serde(default)]
    pub portfolio_twe_after: Option<f64>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Candle {
    pub ts_ms: i64,
    pub open: f64,
    pub high: f64,
    pub low: f64,
    pub close: f64,
    pub volume: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarketSnapshotMeta {
    pub venue: VenueId,
    pub symbol: String,
    pub mark_price: f64,
    pub change_24h_pct: f64,
    pub volume_24h_usd: f64,
    /// Annualized funding rate in percent (e.g. +11.0 means longs pay shorts 11% APR)
    pub funding_apr_pct: f64,
    pub maker_fee_bps: f64,
    pub min_notional: f64,
    pub ts_ms: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RegimeMetrics {
    pub atr_abs: f64,
    pub atr_pct: f64,
    pub daily_atr_pct: f64,
    pub adx_14: f64,
    pub plus_di: f64,
    pub minus_di: f64,
    pub ema_20: f64,
    pub ema_50: f64,
    /// Total price path / net move (>4 = choppy range-bound, <2 = strong trend)
    pub choppiness_ratio: f64,
    /// Most recent bar signed % move (negative = sharp drop)
    pub last_bar_change_pct: f64,
    /// Worst drawdown across recent 3 bars (%)
    pub recent_3bar_drop_pct: f64,
    pub recent_3bar_pump_pct: f64,
    /// 2-day fast EMA (48h) for Scheme 1 overlay regime filter
    #[serde(default)]
    pub ema_fast_2d: f64,
    /// 7-day slow EMA (168h) for Scheme 1 overlay regime filter
    #[serde(default)]
    pub ema_slow_7d: f64,
    /// 7-day Kaufman Efficiency Ratio (0..1; >0.22 = directional trend, <0.15 = chop)
    #[serde(default)]
    pub efficiency_ratio_7d: f64,
    /// Strictly causal prior 10-day close high (excludes current bar)
    #[serde(default)]
    pub donchian_high_10d: f64,
    /// Strictly causal prior 10-day close low (excludes current bar)
    #[serde(default)]
    pub donchian_low_10d: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GridRecommendation {
    pub venue: VenueId,
    pub symbol: String,
    pub direction: GridDirection,
    pub reference_price: f64,
    pub lower_price: f64,
    pub upper_price: f64,
    pub grid_count: usize,
    pub recommended_leverage: u32,
    pub stop_lower_price: Option<f64>,
    pub stop_upper_price: Option<f64>,
    pub est_step_pct: f64,
    pub metrics: RegimeMetrics,
    pub funding_apr_pct: f64,
    pub rationale: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScannerCandidate {
    pub venue: VenueId,
    pub symbol: String,
    pub mark_price: f64,
    pub change_24h_pct: f64,
    pub volume_24h_usd: f64,
    pub funding_apr_pct: f64,
    pub maker_fee_bps: f64,
    pub min_notional: f64,
    pub atr_daily_pct: f64,
    pub adx_14: f64,
    pub choppiness_ratio: f64,
    pub score: f64,
    pub suggested_direction: GridDirection,
    pub suggested_lower: f64,
    pub suggested_upper: f64,
    pub suggested_grid_count: usize,
    pub regime_tag: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortfolioRiskSummary {
    pub venue: VenueId,
    pub equity_usd: f64,
    pub free_margin_usd: f64,
    pub free_margin_ratio: f64,
    pub gross_long_notional_usd: f64,
    pub gross_short_notional_usd: f64,
    pub net_delta_notional_usd: f64,
    /// Current Total Wallet Exposure = max(gross_long, gross_short) / equity
    pub twe_ratio: f64,
    /// Worst-case TWE if all active grids fill to max capacity
    pub worst_case_twe_ratio: f64,
    /// Projected remaining equity if market moves -15% against net exposure
    pub stress_15pct_equity_usd: f64,
    /// Projected remaining equity if market moves -25% against net exposure
    pub stress_25pct_equity_usd: f64,
    pub risk_level: String, // "safe" | "warn" | "danger"
    pub entries_blocked: bool,
    pub block_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BacktestRequest {
    pub config: GridConfig,
    #[serde(default = "default_backtest_days")]
    pub days: u32,
    #[serde(default = "default_backtest_interval")]
    pub interval: String,
    /// When true, always compute Scheme 1 overlay comparison even if `config.overlay.mode == Off`
    #[serde(default)]
    pub compare_overlay: bool,
    /// Optional explicit annualized funding APR (%) on the overlay venue (auto-fetched when None)
    #[serde(default)]
    pub overlay_funding_apr_pct: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OverlayBacktestComparison {
    pub overlay_margin_usd: f64,
    pub combined_initial_capital_usd: f64,
    pub combined_final_equity_usd: f64,
    pub combined_net_pnl_usd: f64,
    pub combined_roi_pct: f64,
    pub combined_annualized_apr_pct: f64,
    pub combined_max_drawdown_usd: f64,
    pub combined_max_drawdown_pct: f64,
    pub combined_calmar_ratio: f64,
    pub overlay_net_pnl_usd: f64,
    pub overlay_realized_pnl_usd: f64,
    pub overlay_unrealized_pnl_usd: f64,
    pub overlay_funding_usd: f64,
    pub overlay_fees_usd: f64,
    pub overlay_trades: u64,
    pub protective_bars_pct: f64,
    pub breakout_bars_pct: f64,
    pub carry_bars_pct: f64,
    pub grid_funding_apr_used: f64,
    pub overlay_funding_apr_used: f64,
    pub funding_spread_apr_used: f64,
    /// Downsampled [ts_ms, combined_equity_usd] aligned with pure grid `equity_curve`
    pub combined_equity_curve: Vec<(i64, f64)>,
}

fn default_backtest_days() -> u32 {
    14
}
fn default_backtest_interval() -> String {
    "1h".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BacktestResult {
    pub valid: bool,
    pub error: Option<String>,
    pub candles_used: usize,
    pub start_ts_ms: i64,
    pub end_ts_ms: i64,
    pub start_price: f64,
    pub end_price: f64,
    pub initial_margin_usd: f64,
    pub final_equity_usd: f64,
    pub realized_grid_pnl_usd: f64,
    pub unrealized_pnl_usd: f64,
    pub total_fees_usd: f64,
    pub total_funding_usd: f64,
    pub net_pnl_usd: f64,
    pub roi_pct: f64,
    pub annualized_apr_pct: f64,
    pub max_drawdown_usd: f64,
    pub max_drawdown_pct: f64,
    pub calmar_ratio: f64,
    pub completed_cycles: u64,
    pub total_fills: u64,
    pub trailing_shifts: u32,
    pub stopped_out: bool,
    pub out_of_range_pct: f64,
    pub trend_paused_pct: f64,
    /// Downsampled [ts_ms, equity_usd] points for SVG chart rendering
    pub equity_curve: Vec<(i64, f64)>,
    /// Optional Scheme 1 dual-curve comparison (pure grid vs grid + Scheme 1 overlay)
    #[serde(default)]
    pub overlay: Option<OverlayBacktestComparison>,
}
