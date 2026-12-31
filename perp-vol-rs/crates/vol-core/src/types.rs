use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn now_ns() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VenueId {
    Bulk,
    Arcus,
    Lighter,
    LighterRh,
    #[serde(rename = "popdex", alias = "pop_dex")]
    PopDex,
    BinanceF,
    SimA,
    SimB,
}

impl VenueId {
    pub fn as_str(self) -> &'static str {
        match self {
            VenueId::Bulk => "bulk",
            VenueId::Arcus => "arcus",
            VenueId::Lighter => "lighter",
            VenueId::LighterRh => "lighter_rh",
            VenueId::PopDex => "popdex",
            VenueId::BinanceF => "binance_f",
            VenueId::SimA => "sim_a",
            VenueId::SimB => "sim_b",
        }
    }

    pub fn from_str_loose(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "bulk" => Some(VenueId::Bulk),
            "arcus" => Some(VenueId::Arcus),
            "lighter" | "lighter-main" | "lighter_main" => Some(VenueId::Lighter),
            "lighter_rh" | "lighter-rh" => Some(VenueId::LighterRh),
            "popdex" | "pop-dex" | "pop_dex" => Some(VenueId::PopDex),
            "binance_f" | "binance-f" | "binance" => Some(VenueId::BinanceF),
            "sim_a" | "sim-a" | "sima" => Some(VenueId::SimA),
            "sim_b" | "sim-b" | "simb" => Some(VenueId::SimB),
            _ => None,
        }
    }

    /// Whether this venue uses USDG collateral (requiring USDG/USDC FX stripping against USDC venues).
    pub fn is_usdg_collateral(self) -> bool {
        matches!(self, VenueId::LighterRh)
    }

    /// Map a canonical base symbol (e.g. "ETH", "SOL", "NVDA") to the venue's native market name.
    pub fn native_symbol(self, canonical: &str) -> String {
        let base = canonical_symbol(canonical);
        match self {
            VenueId::Bulk | VenueId::Arcus | VenueId::SimA | VenueId::SimB => {
                format!("{base}-USD")
            }
            VenueId::Lighter | VenueId::LighterRh => base,
            VenueId::PopDex | VenueId::BinanceF => format!("{base}USDT"),
        }
    }
}

impl fmt::Display for VenueId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Normalize any venue symbol ("ETH-USD", "ETHUSDT", "ETH-PERP", "eth") into canonical base ("ETH").
pub fn canonical_symbol(raw: &str) -> String {
    let s = raw.trim().to_ascii_uppercase();
    let s = s.strip_prefix("IO:").unwrap_or(&s);
    for suffix in ["-USD-PERP", "-USDC", "-USDT", "-PERP", "-USD", "USDT", "USDC"] {
        if let Some(base) = s.strip_suffix(suffix) {
            if !base.is_empty() {
                return base.to_string();
            }
        }
    }
    s.to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

    pub fn sign(self) -> f64 {
        match self {
            Side::Buy => 1.0,
            Side::Sell => -1.0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderPolicy {
    PostOnly,
    Gtc,
    Ioc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolMode {
    /// M2 (Default): Target PostOnly -> Hedge aggressive BBO PostOnly chase + timeout/adverse IOC escape
    CrossMakerMaker,
    /// M1: Target PostOnly -> Hedge immediate IOC (ideal for 0bp Lighter fast hedge)
    CrossMakerTaker,
    /// M4: OI-first funding/basis-gated pair with longer hold & time-decaying exit basis
    BasisHoldPair,
    /// M5 (Route B): Single-venue 0bp Pure-Maker MM anchored to Binance-F fair value
    SingleVenueMm,
}

impl Default for VolMode {
    fn default() -> Self {
        VolMode::CrossMakerMaker
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetClass {
    /// 24/7 crypto perpetuals (uses Binance-F as 5.6ms toxic-flow leader)
    Crypto,
    /// US Equities & Indices (SPY, QQQ, META, TSLA...): gated to Regular session 09:30-15:48 ET,
    /// uses Arcus <-> Lighter-RH mutual hard-pull and USDG/USDC FX stripping.
    UsEquity,
}

impl Default for AssetClass {
    fn default() -> Self {
        AssetClass::Crypto
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectionPolicy {
    /// Pick direction dynamically by funding carry & cross-venue free-margin skew
    Auto,
    /// Strictly trade in the positive cross-venue funding carry direction (never flips against carry)
    CarryAligned,
    /// Pick whichever side (Buy vs Sell) offers higher positive executable Maker+IOC edge vs Hedge
    BestEdge,
    /// Alternate Long / Short across cycles
    Alternate,
    PrimaryLong,
    PrimaryShort,
}

impl Default for DirectionPolicy {
    fn default() -> Self {
        DirectionPolicy::Auto
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TaskStatus {
    Idle,
    Running,
    Paused,
    Degraded,
    HaltedWear,
    HaltedRisk,
    Stopping,
    Stopped,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskStatus::Idle => "IDLE",
            TaskStatus::Running => "RUNNING",
            TaskStatus::Paused => "PAUSED",
            TaskStatus::Degraded => "DEGRADED",
            TaskStatus::HaltedWear => "HALTED_WEAR",
            TaskStatus::HaltedRisk => "HALTED_RISK",
            TaskStatus::Stopping => "STOPPING",
            TaskStatus::Stopped => "STOPPED",
        }
    }

    pub fn from_str_loose(s: &str) -> Self {
        match s.trim().to_ascii_uppercase().as_str() {
            "RUNNING" => TaskStatus::Running,
            "PAUSED" => TaskStatus::Paused,
            "DEGRADED" => TaskStatus::Degraded,
            "HALTED_WEAR" => TaskStatus::HaltedWear,
            "HALTED_RISK" => TaskStatus::HaltedRisk,
            "STOPPING" => TaskStatus::Stopping,
            "STOPPED" => TaskStatus::Stopped,
            _ => TaskStatus::Idle,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CyclePhase {
    Idle,
    QuotingEntry,
    ChasingHedge,
    Holding,
    QuotingExit,
    ChasingExitHedge,
    Escaping,
    Settled,
}

impl CyclePhase {
    pub fn as_str(self) -> &'static str {
        match self {
            CyclePhase::Idle => "IDLE",
            CyclePhase::QuotingEntry => "QUOTING_ENTRY",
            CyclePhase::ChasingHedge => "CHASING_HEDGE",
            CyclePhase::Holding => "HOLDING",
            CyclePhase::QuotingExit => "QUOTING_EXIT",
            CyclePhase::ChasingExitHedge => "CHASING_EXIT_HEDGE",
            CyclePhase::Escaping => "ESCAPING",
            CyclePhase::Settled => "SETTLED",
        }
    }

    pub fn from_str_loose(s: &str) -> Self {
        match s.trim().to_ascii_uppercase().as_str() {
            "QUOTING_ENTRY" => CyclePhase::QuotingEntry,
            "CHASING_HEDGE" => CyclePhase::ChasingHedge,
            "HOLDING" => CyclePhase::Holding,
            "QUOTING_EXIT" => CyclePhase::QuotingExit,
            "CHASING_EXIT_HEDGE" => CyclePhase::ChasingExitHedge,
            "ESCAPING" => CyclePhase::Escaping,
            "SETTLED" => CyclePhase::Settled,
            _ => CyclePhase::Idle,
        }
    }

    pub fn has_open_exposure(self) -> bool {
        matches!(
            self,
            CyclePhase::ChasingHedge
                | CyclePhase::Holding
                | CyclePhase::QuotingExit
                | CyclePhase::ChasingExitHedge
                | CyclePhase::Escaping
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstrumentSpec {
    pub venue: VenueId,
    /// Canonical symbol (e.g. "ETH")
    pub symbol: String,
    /// Native exchange market symbol (e.g. "ETH-USD" on Bulk/Arcus, "ETH" on Lighter)
    pub venue_symbol: String,
    pub market_id: i64,
    pub tick_size: f64,
    pub qty_step: f64,
    pub price_decimals: u32,
    pub size_decimals: u32,
    pub min_qty: f64,
    pub min_notional: f64,
    pub max_leverage: f64,
    pub maker_fee_bps: f64,
    pub taker_fee_bps: f64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct MarketBbo {
    pub bid: f64,
    pub ask: f64,
    pub bid_size: f64,
    pub ask_size: f64,
    pub mark: f64,
    /// Hourly funding rate (e.g. 0.0000125 = ~10.95% APR). Positive means longs pay shorts.
    pub funding_rate_hourly: f64,
    pub ts_ms: i64,
}

impl MarketBbo {
    pub fn mid(&self) -> f64 {
        if self.bid > 0.0 && self.ask > 0.0 {
            0.5 * (self.bid + self.ask)
        } else if self.mark > 0.0 {
            self.mark
        } else {
            self.bid.max(self.ask)
        }
    }

    pub fn spread_bps(&self) -> f64 {
        let m = self.mid();
        if m > 0.0 && self.bid > 0.0 && self.ask >= self.bid {
            (self.ask - self.bid) / m * 10_000.0
        } else {
            999.0
        }
    }

    pub fn is_valid(&self) -> bool {
        self.bid > 0.0 && self.ask >= self.bid && self.mid() > 0.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PositionSnapshot {
    pub venue: VenueId,
    /// Canonical symbol
    pub symbol: String,
    /// Signed base quantity (>0 long, <0 short)
    pub qty: f64,
    pub entry_price: f64,
    pub mark_price: f64,
    pub unrealized_pnl: f64,
    pub liq_price: Option<f64>,
    pub leverage: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AccountSnapshot {
    pub venue: VenueId,
    pub equity_usd: f64,
    pub free_margin_usd: f64,
    pub margin_used_usd: f64,
    pub positions: Vec<PositionSnapshot>,
    pub ts_ms: i64,
}

impl AccountSnapshot {
    pub fn free_margin_ratio(&self) -> f64 {
        if self.equity_usd > 1e-6 {
            (self.free_margin_usd / self.equity_usd).clamp(0.0, 1.0)
        } else {
            0.0
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExchangeOrder {
    pub venue: VenueId,
    /// Canonical symbol
    pub symbol: String,
    pub order_id: String,
    pub client_order_id: Option<String>,
    pub side: Side,
    pub price: f64,
    pub qty: f64,
    pub filled_qty: f64,
    pub reduce_only: bool,
    pub status: String,
    pub ts_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FillEvent {
    pub venue: VenueId,
    /// Canonical symbol
    pub symbol: String,
    pub trade_id: String,
    pub order_id: String,
    pub client_order_id: Option<String>,
    pub side: Side,
    pub price: f64,
    pub qty: f64,
    /// Positive = fee paid, negative = maker rebate earned
    pub fee_usd: f64,
    pub is_maker: bool,
    pub ts_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolTaskConfig {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub mode: VolMode,
    #[serde(default)]
    pub asset_class: AssetClass,
    pub primary_venue: VenueId,
    pub hedge_venue: VenueId,
    /// True when BOTH legs are target exchanges (e.g. Bulk <-> Arcus dual farming).
    /// False when hedge_venue is a zero-fee hedge rail (e.g. Bulk <-> Lighter).
    #[serde(default = "default_true")]
    pub count_hedge_as_target: bool,
    /// Candidate canonical symbols (e.g. ["ETH", "SOL", "XRP"]). Engine dynamically picks the best non-conflicting one.
    pub symbols: Vec<String>,
    /// Base notional per leg per cycle (USD). Actual order size is jittered around this value.
    #[serde(default = "default_notional_per_cycle")]
    pub notional_per_cycle_usd: f64,
    /// Fractional size jitter (e.g. 0.20 = +/-20% anti-pattern randomization).
    #[serde(default = "default_size_jitter")]
    pub size_jitter_pct: f64,
    /// Daily target volume (counted according to count_hedge_as_target).
    #[serde(default = "default_daily_target_vol")]
    pub daily_target_volume_usd: f64,
    /// Hard daily loss cap for this task (USD).
    #[serde(default = "default_daily_burn_cap")]
    pub daily_burn_cap_usd: f64,
    /// Rolling wear bps warning threshold (widens entry / slows pace).
    #[serde(default = "default_wear_warn_bps")]
    pub rolling_wear_warn_bps: f64,
    /// Rolling wear bps halt threshold (pauses task into HALTED_WEAR).
    #[serde(default = "default_wear_halt_bps")]
    pub rolling_wear_halt_bps: f64,
    /// Rolling target-volume window (USD) used to evaluate wear circuit breaker.
    #[serde(default = "default_wear_window_usd")]
    pub rolling_wear_window_usd: f64,
    /// Randomized OI holding duration bounds (seconds).
    #[serde(default = "default_hold_min")]
    pub hold_min_secs: u64,
    #[serde(default = "default_hold_max")]
    pub hold_max_secs: u64,
    /// Randomized cooldown between completed cycles (seconds).
    #[serde(default = "default_cooldown_min")]
    pub cooldown_min_secs: u64,
    #[serde(default = "default_cooldown_max")]
    pub cooldown_max_secs: u64,
    /// Passive offset behind BBO for primary PostOnly quote (0.0 = join top of book).
    #[serde(default)]
    pub entry_offset_bps: f64,
    /// Maximum adverse cross-venue basis (bps) tolerated before pausing entry quote.
    #[serde(default = "default_max_entry_adverse_basis")]
    pub max_entry_adverse_basis_bps: f64,
    /// Time-decaying exit reservation edge (bps): starts strict, decays to exit_end_edge_bps as hold elapses.
    #[serde(default = "default_exit_start_edge")]
    pub exit_start_edge_bps: f64,
    #[serde(default = "default_exit_end_edge")]
    pub exit_end_edge_bps: f64,
    /// Maker-Maker hedge chase timeout (ms) before falling back to IOC escape.
    #[serde(default = "default_chase_timeout_ms")]
    pub chase_timeout_ms: u64,
    /// Adverse Binance Leader move (bps) during hedge chase that triggers immediate IOC escape.
    #[serde(default = "default_chase_adverse_bps")]
    pub chase_adverse_bps: f64,
    /// Binance Leader 250ms jump (bps) that triggers hard-pull of resting quotes (Crypto).
    #[serde(default = "default_toxic_jump_bps")]
    pub toxic_jump_bps: f64,
    /// Cross-venue mutual 250ms jump (bps) that triggers hard-pull for US Equities (Arcus <-> Lighter-RH).
    #[serde(default = "default_equity_jump_pull_bps")]
    pub equity_jump_pull_bps: f64,
    /// Automatically unwind open US Equity cycles during PreClose (15:48-15:58 ET) so thin extended risk isn't held.
    #[serde(default = "default_true")]
    pub eod_flatten_equity: bool,
    /// Slippage cap (bps) on IOC hedge / emergency flatten limit orders.
    #[serde(default = "default_ioc_slippage_bps")]
    pub ioc_slippage_bps: f64,
    /// Max resting entry quote age (seconds) before refresh/cancel.
    #[serde(default = "default_max_order_age")]
    pub max_order_age_secs: u64,
    #[serde(default)]
    pub direction_policy: DirectionPolicy,
    /// Minimum cross-venue funding carry APR (%) required to open a new cycle (0.0 = disabled).
    #[serde(default)]
    pub min_funding_carry_apr_pct: f64,
    /// Optional extended hold cap (seconds) when live carry remains positive and cycle is still underwater (0 = disabled).
    #[serde(default)]
    pub carry_extend_hold_max_secs: u64,
    #[serde(default = "default_leverage")]
    pub leverage: u32,

    // -------------------- Route C: High-Throughput Cross-Venue Upgrades --------------------
    /// Number of concurrent symbol slots for cross-venue tasks (1 = legacy serial; 2..=6 = parallel symbols).
    #[serde(default = "default_max_concurrent_cycles")]
    pub max_concurrent_cycles: usize,
    /// Hard-gate entries if hedge venue live taker_fee_bps > 0.05bp (prevents surprise Lighter Advanced fee bleed).
    #[serde(default)]
    pub require_zero_fee_hedge: bool,
    /// Fast Binance-F fair-price pull threshold (bps) for resting entry/exit quotes (0.0 = disabled, use 0.5..0.8 for fast vol).
    #[serde(default)]
    pub entry_fair_pull_bps: f64,
    /// Minimum ms between non-urgent entry BBO drift requotes (default 3500ms; 800..1500ms for fast vol).
    #[serde(default = "default_entry_requote_ms")]
    pub entry_requote_ms: u64,

    // -------------------- Route B: Mode M5 Single-Venue Pure-Maker MM --------------------
    /// Maximum single-symbol inventory notional (USD) for Mode M5.
    #[serde(default = "default_mm_max_pos")]
    pub mm_max_pos_notional_usd: f64,
    /// Minimum maker venue book spread (bps) required to quote two-sided entries in Mode M5.
    #[serde(default = "default_mm_min_spread")]
    pub mm_min_spread_bps: f64,
    /// Base half-spread edge (bps) around reservation price in Mode M5.
    #[serde(default = "default_mm_edge")]
    pub mm_edge_bps: f64,
    /// Linear Avellaneda-Stoikov inventory skew (bps) at full max_pos in Mode M5.
    #[serde(default = "default_mm_inv_skew")]
    pub mm_inv_skew_bps: f64,
    /// Lag-only arming threshold (bps) for ultra-tight books like Bulk BTC/ETH/SOL (0.0 = continuous two-sided).
    #[serde(default)]
    pub mm_lag_arm_bps: f64,
    /// Minimum ms between non-urgent quote updates per symbol in Mode M5.
    #[serde(default = "default_mm_min_requote_ms")]
    pub mm_min_requote_ms: u64,
    /// Minimum price drift (bps) before replacing a resting quote in Mode M5.
    #[serde(default = "default_mm_deadband_bps")]
    pub mm_deadband_bps: f64,
    /// Extreme adverse unrealized loss stop-loss (bps) triggering emergency flatten in Mode M5.
    #[serde(default = "default_mm_hard_stop_bps")]
    pub mm_hard_stop_bps: f64,
    /// Horizon (secs) over which reducing exit quote linearly tightens toward touch in Mode M5.
    #[serde(default = "default_mm_exit_tighten_secs")]
    pub mm_exit_tighten_secs: u64,
}

fn default_true() -> bool {
    true
}
fn default_notional_per_cycle() -> f64 {
    250.0
}
fn default_size_jitter() -> f64 {
    0.20
}
fn default_daily_target_vol() -> f64 {
    60_000.0
}
fn default_daily_burn_cap() -> f64 {
    12.0
}
fn default_wear_warn_bps() -> f64 {
    2.2
}
fn default_wear_halt_bps() -> f64 {
    3.5
}
fn default_wear_window_usd() -> f64 {
    15_000.0
}
fn default_hold_min() -> u64 {
    900
}
fn default_hold_max() -> u64 {
    2700
}
fn default_cooldown_min() -> u64 {
    45
}
fn default_cooldown_max() -> u64 {
    180
}
fn default_max_entry_adverse_basis() -> f64 {
    2.5
}
fn default_exit_start_edge() -> f64 {
    1.5
}
fn default_exit_end_edge() -> f64 {
    -0.5
}
fn default_chase_timeout_ms() -> u64 {
    2500
}
fn default_chase_adverse_bps() -> f64 {
    2.0
}
fn default_toxic_jump_bps() -> f64 {
    1.8
}
fn default_equity_jump_pull_bps() -> f64 {
    4.5
}
fn default_ioc_slippage_bps() -> f64 {
    25.0
}
fn default_max_order_age() -> u64 {
    120
}
fn default_leverage() -> u32 {
    4
}
fn default_max_concurrent_cycles() -> usize {
    1
}
fn default_entry_requote_ms() -> u64 {
    3_500
}
fn default_mm_max_pos() -> f64 {
    600.0
}
fn default_mm_min_spread() -> f64 {
    0.8
}
fn default_mm_edge() -> f64 {
    0.35
}
fn default_mm_inv_skew() -> f64 {
    4.0
}
fn default_mm_min_requote_ms() -> u64 {
    2_000
}
fn default_mm_deadband_bps() -> f64 {
    0.8
}
fn default_mm_hard_stop_bps() -> f64 {
    45.0
}
fn default_mm_exit_tighten_secs() -> u64 {
    60
}

impl VolTaskConfig {
    pub fn validate(&self) -> anyhow::Result<()> {
        if self.id.trim().is_empty() {
            anyhow::bail!("task id must not be empty");
        }
        if self.mode != VolMode::SingleVenueMm && self.primary_venue == self.hedge_venue {
            anyhow::bail!("primary_venue and hedge_venue must differ");
        }
        if self.symbols.is_empty() {
            anyhow::bail!("symbols list must not be empty");
        }
        if !(self.notional_per_cycle_usd >= 15.0 && self.notional_per_cycle_usd.is_finite()) {
            anyhow::bail!("notional_per_cycle_usd must be >= 15.0");
        }
        if !(0.0..=0.5).contains(&self.size_jitter_pct) {
            anyhow::bail!("size_jitter_pct must be in [0.0, 0.5]");
        }
        if self.hold_max_secs < self.hold_min_secs {
            anyhow::bail!("hold_max_secs must be >= hold_min_secs");
        }
        if self.cooldown_max_secs < self.cooldown_min_secs {
            anyhow::bail!("cooldown_max_secs must be >= cooldown_min_secs");
        }
        if self.daily_burn_cap_usd <= 0.0 {
            anyhow::bail!("daily_burn_cap_usd must be > 0");
        }
        if self.rolling_wear_halt_bps <= 0.0 {
            anyhow::bail!("rolling_wear_halt_bps must be > 0");
        }
        if self.leverage == 0 || self.leverage > 20 {
            anyhow::bail!("leverage must be in 1..=20");
        }
        if self.max_concurrent_cycles == 0 || self.max_concurrent_cycles > 6 {
            anyhow::bail!("max_concurrent_cycles must be in 1..=6");
        }
        Ok(())
    }

    pub fn canonical_symbols(&self) -> Vec<String> {
        self.symbols.iter().map(|s| canonical_symbol(s)).collect()
    }
}

/// Complete lifecycle & trade-level attribution record of a single volume cycle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CycleRecord {
    pub cycle_id: String,
    pub task_id: String,
    pub mode: VolMode,
    pub primary_venue: VenueId,
    pub hedge_venue: VenueId,
    pub count_hedge_as_target: bool,
    pub symbol: String,
    pub primary_side: Side,
    pub phase: CyclePhase,
    pub target_qty: f64,
    pub planned_hold_secs: u64,
    pub started_ts_ms: i64,
    pub entered_ts_ms: Option<i64>,
    pub settled_ts_ms: Option<i64>,

    // Primary leg fill accumulators
    pub primary_entry_qty: f64,
    pub primary_entry_notional: f64,
    pub primary_exit_qty: f64,
    pub primary_exit_notional: f64,
    pub primary_fee_usd: f64,

    // Hedge leg fill accumulators
    pub hedge_entry_qty: f64,
    pub hedge_entry_notional: f64,
    pub hedge_exit_qty: f64,
    pub hedge_exit_notional: f64,
    pub hedge_fee_usd: f64,

    // Execution quality & attribution
    pub entry_hedge_was_maker: bool,
    pub exit_hedge_was_maker: bool,
    pub chase_escape_count: u32,
    pub entry_basis_bps: f64,
    pub exit_basis_bps: f64,
    pub est_funding_pnl_usd: f64,
    #[serde(default)]
    pub primary_est_funding_usd: f64,
    #[serde(default)]
    pub hedge_est_funding_usd: f64,
    pub markout_1s_bps: Option<f64>,

    // Derived settled/current attribution
    pub primary_volume_usd: f64,
    pub hedge_volume_usd: f64,
    pub target_volume_usd: f64,
    pub gross_spread_pnl_usd: f64,
    pub net_pnl_usd: f64,
    pub wear_bps: f64,
    pub cpm_usd_per_m: f64,
    pub close_reason: Option<String>,
}

impl CycleRecord {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        cycle_id: String,
        task: &VolTaskConfig,
        symbol: String,
        primary_side: Side,
        target_qty: f64,
        planned_hold_secs: u64,
        now_ms: i64,
    ) -> Self {
        Self {
            cycle_id,
            task_id: task.id.clone(),
            mode: task.mode,
            primary_venue: task.primary_venue,
            hedge_venue: task.hedge_venue,
            count_hedge_as_target: task.count_hedge_as_target,
            symbol,
            primary_side,
            phase: CyclePhase::QuotingEntry,
            target_qty,
            planned_hold_secs,
            started_ts_ms: now_ms,
            entered_ts_ms: None,
            settled_ts_ms: None,
            primary_entry_qty: 0.0,
            primary_entry_notional: 0.0,
            primary_exit_qty: 0.0,
            primary_exit_notional: 0.0,
            primary_fee_usd: 0.0,
            hedge_entry_qty: 0.0,
            hedge_entry_notional: 0.0,
            hedge_exit_qty: 0.0,
            hedge_exit_notional: 0.0,
            hedge_fee_usd: 0.0,
            entry_hedge_was_maker: false,
            exit_hedge_was_maker: false,
            chase_escape_count: 0,
            entry_basis_bps: 0.0,
            exit_basis_bps: 0.0,
            est_funding_pnl_usd: 0.0,
            primary_est_funding_usd: 0.0,
            hedge_est_funding_usd: 0.0,
            markout_1s_bps: None,
            primary_volume_usd: 0.0,
            hedge_volume_usd: 0.0,
            target_volume_usd: 0.0,
            gross_spread_pnl_usd: 0.0,
            net_pnl_usd: 0.0,
            wear_bps: 0.0,
            cpm_usd_per_m: 0.0,
            close_reason: None,
        }
    }

    /// Net signed open qty on primary leg (>0 long, <0 short).
    pub fn primary_open_qty(&self) -> f64 {
        let open = (self.primary_entry_qty - self.primary_exit_qty).max(0.0);
        open * self.primary_side.sign()
    }

    /// Net signed open qty on hedge leg (opposite of primary).
    pub fn hedge_open_qty(&self) -> f64 {
        let open = (self.hedge_entry_qty - self.hedge_exit_qty).max(0.0);
        open * self.primary_side.opposite().sign()
    }

    pub fn primary_entry_vwap(&self) -> f64 {
        if self.primary_entry_qty > 1e-12 {
            self.primary_entry_notional / self.primary_entry_qty
        } else {
            0.0
        }
    }

    pub fn hedge_entry_vwap(&self) -> f64 {
        if self.hedge_entry_qty > 1e-12 {
            self.hedge_entry_notional / self.hedge_entry_qty
        } else {
            0.0
        }
    }

    pub fn primary_exit_vwap(&self) -> f64 {
        if self.primary_exit_qty > 1e-12 {
            self.primary_exit_notional / self.primary_exit_qty
        } else {
            0.0
        }
    }

    pub fn hedge_exit_vwap(&self) -> f64 {
        if self.hedge_exit_qty > 1e-12 {
            self.hedge_exit_notional / self.hedge_exit_qty
        } else {
            0.0
        }
    }

    /// Recompute exact trade-level gross PnL, net PnL, volumes, wear_bps, and CPM.
    /// If the cycle is still open, pass `mark_price` to include mark-to-market of open legs.
    pub fn recompute_attribution(&mut self, mark_price: Option<f64>) {
        self.primary_volume_usd = self.primary_entry_notional + self.primary_exit_notional;
        self.hedge_volume_usd = self.hedge_entry_notional + self.hedge_exit_notional;
        self.target_volume_usd = if self.count_hedge_as_target {
            self.primary_volume_usd + self.hedge_volume_usd
        } else {
            self.primary_volume_usd
        };

        // Signed cashflow: sells add cash, buys spend cash.
        let primary_cash = match self.primary_side {
            Side::Buy => self.primary_exit_notional - self.primary_entry_notional,
            Side::Sell => self.primary_entry_notional - self.primary_exit_notional,
        };
        let hedge_cash = match self.primary_side.opposite() {
            Side::Buy => self.hedge_exit_notional - self.hedge_entry_notional,
            Side::Sell => self.hedge_entry_notional - self.hedge_exit_notional,
        };
        let mtm = if let Some(mp) = mark_price.filter(|p| *p > 0.0) {
            (self.primary_open_qty() + self.hedge_open_qty()) * mp
        } else {
            0.0
        };
        self.gross_spread_pnl_usd = primary_cash + hedge_cash + mtm;
        self.net_pnl_usd = self.gross_spread_pnl_usd
            - self.primary_fee_usd
            - self.hedge_fee_usd
            + self.est_funding_pnl_usd;

        if self.primary_entry_qty > 1e-12 && self.hedge_entry_qty > 1e-12 {
            let p_in = self.primary_entry_vwap();
            let h_in = self.hedge_entry_vwap();
            if h_in > 0.0 {
                self.entry_basis_bps = (p_in / h_in - 1.0) * 10_000.0;
            }
        }
        if self.primary_exit_qty > 1e-12 && self.hedge_exit_qty > 1e-12 {
            let p_out = self.primary_exit_vwap();
            let h_out = self.hedge_exit_vwap();
            if h_out > 0.0 {
                self.exit_basis_bps = (p_out / h_out - 1.0) * 10_000.0;
            }
        }

        if self.target_volume_usd > 1e-6 {
            self.wear_bps = (-self.net_pnl_usd / self.target_volume_usd) * 10_000.0;
            self.cpm_usd_per_m = self.wear_bps * 100.0;
        } else {
            self.wear_bps = 0.0;
            self.cpm_usd_per_m = 0.0;
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AttributionSummary {
    pub bulk_volume_usd: f64,
    pub arcus_volume_usd: f64,
    pub lighter_volume_usd: f64,
    #[serde(default)]
    pub lighter_rh_volume_usd: f64,
    #[serde(default)]
    pub popdex_volume_usd: f64,
    pub target_volume_usd: f64,
    pub total_volume_usd: f64,
    pub primary_fee_usd: f64,
    pub hedge_fee_usd: f64,
    pub gross_spread_pnl_usd: f64,
    pub funding_pnl_usd: f64,
    pub net_pnl_usd: f64,
    pub wear_bps: f64,
    pub cpm_usd_per_m: f64,
    pub completed_cycles: usize,
    pub hedge_legs_total: usize,
    pub hedge_legs_maker: usize,
    pub chase_maker_rate_pct: f64,
    pub chase_escapes: u32,
    pub avg_markout_1s_bps: f64,
}

impl AttributionSummary {
    pub fn venue_volume(&self, v: VenueId) -> f64 {
        match v {
            VenueId::Bulk => self.bulk_volume_usd,
            VenueId::Arcus => self.arcus_volume_usd,
            VenueId::Lighter => self.lighter_volume_usd,
            VenueId::LighterRh => self.lighter_rh_volume_usd,
            VenueId::PopDex => self.popdex_volume_usd,
            _ => 0.0,
        }
    }

    pub fn from_cycles(cycles: &[CycleRecord]) -> Self {
        let mut s = Self::default();
        let mut markout_sum = 0.0;
        let mut markout_cnt = 0usize;
        for c in cycles {
            match c.primary_venue {
                VenueId::Bulk => s.bulk_volume_usd += c.primary_volume_usd,
                VenueId::Arcus => s.arcus_volume_usd += c.primary_volume_usd,
                VenueId::Lighter => s.lighter_volume_usd += c.primary_volume_usd,
                VenueId::LighterRh => s.lighter_rh_volume_usd += c.primary_volume_usd,
                VenueId::PopDex => s.popdex_volume_usd += c.primary_volume_usd,
                _ => {}
            }
            match c.hedge_venue {
                VenueId::Bulk => s.bulk_volume_usd += c.hedge_volume_usd,
                VenueId::Arcus => s.arcus_volume_usd += c.hedge_volume_usd,
                VenueId::Lighter => s.lighter_volume_usd += c.hedge_volume_usd,
                VenueId::LighterRh => s.lighter_rh_volume_usd += c.hedge_volume_usd,
                VenueId::PopDex => s.popdex_volume_usd += c.hedge_volume_usd,
                _ => {}
            }
            s.target_volume_usd += c.target_volume_usd;
            s.total_volume_usd += c.primary_volume_usd + c.hedge_volume_usd;
            s.primary_fee_usd += c.primary_fee_usd;
            s.hedge_fee_usd += c.hedge_fee_usd;
            s.gross_spread_pnl_usd += c.gross_spread_pnl_usd;
            s.funding_pnl_usd += c.est_funding_pnl_usd;
            s.net_pnl_usd += c.net_pnl_usd;
            s.chase_escapes += c.chase_escape_count;
            if c.phase == CyclePhase::Settled
                && (c.target_volume_usd > 1e-6 || c.primary_entry_qty > 1e-12)
            {
                s.completed_cycles += 1;
            }
            if c.hedge_entry_qty > 1e-12 {
                s.hedge_legs_total += 1;
                if c.entry_hedge_was_maker {
                    s.hedge_legs_maker += 1;
                }
            }
            if c.hedge_exit_qty > 1e-12 {
                s.hedge_legs_total += 1;
                if c.exit_hedge_was_maker {
                    s.hedge_legs_maker += 1;
                }
            }
            if let Some(m) = c.markout_1s_bps {
                markout_sum += m;
                markout_cnt += 1;
            }
        }
        if s.target_volume_usd > 1e-6 {
            s.wear_bps = (-s.net_pnl_usd / s.target_volume_usd) * 10_000.0;
            s.cpm_usd_per_m = s.wear_bps * 100.0;
        }
        if s.hedge_legs_total > 0 {
            s.chase_maker_rate_pct = (s.hedge_legs_maker as f64 / s.hedge_legs_total as f64) * 100.0;
        }
        if markout_cnt > 0 {
            s.avg_markout_1s_bps = markout_sum / markout_cnt as f64;
        }
        s
    }
}

/// Foreign position / order occupancy detected on a shared API account.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForeignOccupancy {
    pub venue: VenueId,
    pub symbol: String,
    pub foreign_pos_qty: f64,
    pub foreign_open_orders: usize,
    pub reason: String,
    pub updated_ts_ms: i64,
}

/// Cumulative realized cashflow attributed strictly to `perp-vol-rs` on a single venue.
/// Used by co-located engines (e.g. `perp-arb-rs`) on shared accounts to subtract vol-bot
/// realized PnL, fees, and funding from raw account equity without cross-engine PnL pollution.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VenueCashflowEntry {
    pub realized_price_pnl_usd: f64,
    pub fee_usd: f64,
    pub est_funding_usd: f64,
    /// Net realized equity impact on this venue (`realized_price_pnl_usd - fee_usd + est_funding_usd`).
    pub net_cashflow_usd: f64,
    pub open_notional_usd: f64,
    pub cycles_count: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VenueLedgerSnapshot {
    pub updated_ts_ms: i64,
    /// Keyed by cross-engine canonical venue slug (`"arcus"`, `"lighter-main"`, `"lighter-rh"`, `"popdex"`, `"bulk"`).
    pub venues: std::collections::BTreeMap<String, VenueCashflowEntry>,
}

impl VenueLedgerSnapshot {
    pub fn arb_venue_slug(v: VenueId) -> &'static str {
        match v {
            VenueId::Bulk => "bulk",
            VenueId::Arcus => "arcus",
            VenueId::Lighter => "lighter-main",
            VenueId::LighterRh => "lighter-rh",
            VenueId::PopDex => "popdex",
            VenueId::BinanceF => "binance_f",
            VenueId::SimA => "sim_a",
            VenueId::SimB => "sim_b",
        }
    }

    pub fn from_cycles(cycles: &[CycleRecord], updated_ts_ms: i64) -> Self {
        let mut venues: std::collections::BTreeMap<String, VenueCashflowEntry> =
            std::collections::BTreeMap::new();
        for c in cycles {
            let has_primary = c.primary_entry_qty > 1e-12
                || c.primary_exit_qty > 1e-12
                || c.primary_fee_usd.abs() > 1e-12
                || c.primary_est_funding_usd.abs() > 1e-12;
            if has_primary {
                let entry = venues
                    .entry(Self::arb_venue_slug(c.primary_venue).to_string())
                    .or_default();
                let closed = c.primary_entry_qty.min(c.primary_exit_qty);
                if closed > 1e-12 && c.primary_entry_qty > 1e-12 && c.primary_exit_qty > 1e-12 {
                    let avg_in = c.primary_entry_notional / c.primary_entry_qty;
                    let avg_out = c.primary_exit_notional / c.primary_exit_qty;
                    entry.realized_price_pnl_usd +=
                        c.primary_side.sign() * (avg_out - avg_in) * closed;
                }
                entry.fee_usd += c.primary_fee_usd;
                entry.est_funding_usd += c.primary_est_funding_usd;
                let open = (c.primary_entry_qty - c.primary_exit_qty).max(0.0);
                if open > 1e-12 && c.primary_entry_qty > 1e-12 {
                    entry.open_notional_usd += open * (c.primary_entry_notional / c.primary_entry_qty);
                }
                entry.cycles_count += 1;
            }

            let has_hedge = c.hedge_entry_qty > 1e-12
                || c.hedge_exit_qty > 1e-12
                || c.hedge_fee_usd.abs() > 1e-12
                || c.hedge_est_funding_usd.abs() > 1e-12;
            if has_hedge {
                let entry = venues
                    .entry(Self::arb_venue_slug(c.hedge_venue).to_string())
                    .or_default();
                let closed = c.hedge_entry_qty.min(c.hedge_exit_qty);
                if closed > 1e-12 && c.hedge_entry_qty > 1e-12 && c.hedge_exit_qty > 1e-12 {
                    let avg_in = c.hedge_entry_notional / c.hedge_entry_qty;
                    let avg_out = c.hedge_exit_notional / c.hedge_exit_qty;
                    entry.realized_price_pnl_usd +=
                        c.primary_side.opposite().sign() * (avg_out - avg_in) * closed;
                }
                entry.fee_usd += c.hedge_fee_usd;
                entry.est_funding_usd += c.hedge_est_funding_usd;
                let open = (c.hedge_entry_qty - c.hedge_exit_qty).max(0.0);
                if open > 1e-12 && c.hedge_entry_qty > 1e-12 {
                    entry.open_notional_usd += open * (c.hedge_entry_notional / c.hedge_entry_qty);
                }
                entry.cycles_count += 1;
            }
        }
        for e in venues.values_mut() {
            e.net_cashflow_usd = e.realized_price_pnl_usd - e.fee_usd + e.est_funding_usd;
        }
        Self {
            updated_ts_ms,
            venues,
        }
    }
}

#[cfg(test)]
mod venue_ledger_tests {
    use super::*;

    #[test]
    fn venue_ledger_splits_cross_venue_cashflows_exactly() {
        let cfg = VolTaskConfig {
            id: "t".into(),
            name: "t".into(),
            mode: VolMode::CrossMakerMaker,
            asset_class: AssetClass::Crypto,
            primary_venue: VenueId::Bulk,
            hedge_venue: VenueId::Arcus,
            count_hedge_as_target: true,
            symbols: vec!["ETH".into()],
            notional_per_cycle_usd: 200.0,
            size_jitter_pct: 0.0,
            daily_target_volume_usd: 10000.0,
            daily_burn_cap_usd: 10.0,
            rolling_wear_warn_bps: 2.0,
            rolling_wear_halt_bps: 3.5,
            rolling_wear_window_usd: 5000.0,
            hold_min_secs: 60,
            hold_max_secs: 120,
            cooldown_min_secs: 10,
            cooldown_max_secs: 20,
            entry_offset_bps: 0.0,
            max_entry_adverse_basis_bps: 2.5,
            exit_start_edge_bps: 1.0,
            exit_end_edge_bps: -0.5,
            chase_timeout_ms: 2000,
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
            entry_requote_ms: 3500,
            mm_max_pos_notional_usd: 600.0,
            mm_min_spread_bps: 0.8,
            mm_edge_bps: 0.35,
            mm_inv_skew_bps: 4.0,
            mm_lag_arm_bps: 0.0,
            mm_min_requote_ms: 2000,
            mm_deadband_bps: 0.8,
            mm_hard_stop_bps: 45.0,
            mm_exit_tighten_secs: 60,
        };
        // Bulk Long 0.1 ETH @ 2000 -> closed @ 2100 (+$10, 0 fee, -$0.02 funding)
        // Arcus Short 0.1 ETH @ 2000 -> closed @ 2100 (-$10, $0.08 fee, +$0.03 funding)
        let mut c = CycleRecord::new("c1".into(), &cfg, "ETH".into(), Side::Buy, 0.1, 60, 1000);
        c.primary_entry_qty = 0.1;
        c.primary_entry_notional = 200.0;
        c.primary_exit_qty = 0.1;
        c.primary_exit_notional = 210.0;
        c.primary_fee_usd = 0.0;
        c.primary_est_funding_usd = -0.02;
        c.hedge_entry_qty = 0.1;
        c.hedge_entry_notional = 200.0;
        c.hedge_exit_qty = 0.1;
        c.hedge_exit_notional = 210.0;
        c.hedge_fee_usd = 0.08;
        c.hedge_est_funding_usd = 0.03;
        c.est_funding_pnl_usd = 0.01;

        let ledger = VenueLedgerSnapshot::from_cycles(&[c], 2000);
        let bulk = &ledger.venues["bulk"];
        let arcus = &ledger.venues["arcus"];
        assert!((bulk.realized_price_pnl_usd - 10.0).abs() < 1e-9);
        assert!((bulk.net_cashflow_usd - 9.98).abs() < 1e-9);
        assert!((arcus.realized_price_pnl_usd - (-10.0)).abs() < 1e-9);
        assert!((arcus.net_cashflow_usd - (-10.05)).abs() < 1e-9);
        // Cross-venue sum equals exact total net PnL (-$0.08 fee + $0.01 funding = -$0.07)!
        assert!(((bulk.net_cashflow_usd + arcus.net_cashflow_usd) - (-0.07)).abs() < 1e-9);
    }
}
