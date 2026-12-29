use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MmConfig {
    pub general: GeneralConfig,
    pub risk: RiskConfig,
    pub quota: QuotaConfig,
    pub shadow: ShadowConfig,
    pub track_io: TrackConfig,
    /// Optional Shadow-only wide-spread self-anchored multi-level grid on `entropy-io` pre-IPO coins
    /// (aligned to `0x215df04b`'s `io:PRL` 13-bid/12-ask ladder earning +28bp net!).
    #[serde(default = "default_disabled_track")]
    pub track_io_grid: TrackConfig,
    pub track_alt: TrackConfig,
    #[serde(default = "default_disabled_track")]
    pub track_xyz: TrackConfig,
    /// Optional Shadow-only multi-venue tracks (Arcus event-driven spike + Bulk 0.00bp Maker)
    #[serde(default = "default_disabled_track")]
    pub track_arcus: TrackConfig,
    #[serde(default = "default_disabled_track")]
    pub track_bulk: TrackConfig,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GeneralConfig {
    #[serde(default = "default_shadow_capital")]
    pub shadow_capital_usd: f64,
    #[serde(default = "default_state_path")]
    pub state_path: String,
    #[serde(default = "default_fills_path")]
    pub fills_path: String,
    #[serde(default = "default_equity_path")]
    pub equity_path: String,
    #[serde(default = "default_status_interval")]
    pub status_log_interval_sec: u64,
    #[serde(default = "default_state_flush_ms")]
    pub state_flush_interval_ms: u64,
    #[serde(default = "default_equity_flush_sec")]
    pub equity_flush_interval_sec: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RiskConfig {
    #[serde(default = "default_daily_loss")]
    pub max_daily_loss_usd: f64,
    #[serde(default = "default_gross_notional")]
    pub max_total_gross_notional_usd: f64,
    #[serde(default = "default_stale_ms")]
    pub max_book_stale_ms: i64,
    #[serde(default = "default_hard_stop_bps")]
    pub hard_stop_loss_bps: f64,
    /// Freeze symbol opening quotes for N seconds after a hard-stop flatten (prevents re-entering freight trains!)
    #[serde(default = "default_hard_stop_cd_sec")]
    pub hard_stop_cooldown_sec: i64,
    /// `<= 0.0` disables time-based Taker flatten (100% pure-Maker mode matching 0x215df04b).
    #[serde(default)]
    pub max_hold_sec: f64,
    #[serde(default = "default_true")]
    pub allow_emergency_ioc: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct QuotaConfig {
    #[serde(default = "default_poll_sec")]
    pub poll_interval_sec: u64,
    #[serde(default = "default_soft_pct")]
    pub soft_usage_pct: f64,
    #[serde(default = "default_hard_reserve")]
    pub hard_reserve_requests: u64,
    #[serde(default = "default_throttle_mult")]
    pub throttle_multiplier: f64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ShadowConfig {
    #[serde(default)]
    pub profile: Option<ShadowProfile>,
    // Enabled only in the experimental arm, after applying its size limits.
    #[serde(skip)]
    pub alt_flow: Option<(i64, f64)>,
    /// Lot precision for historical tapes that did not record instrument metadata.
    #[serde(default)]
    pub replay_size_decimals: HashMap<String, u32>,
    #[serde(default = "default_latency_ms")]
    pub order_latency_ms: i64,
    /// Simulated cancel in-flight latency (ms): resting shadow order stays exposed to adverse fills
    /// during `[cancel_sent_ms, cancel_sent_ms + cancel_latency_ms)`.
    #[serde(default = "default_cancel_latency_ms")]
    pub cancel_latency_ms: i64,
    #[serde(default = "default_queue_frac")]
    pub join_queue_fraction: f64,
    /// Conservative trade-through fill volume multiplier (`1.0` caps fill at printed `trade_sz`;
    /// `0.0` restores uncapped full-order fill for legacy comparison).
    #[serde(default = "default_trade_through_cap")]
    pub trade_through_cap_mult: f64,
    /// Re-validate ALO post-only constraint when order arrives at matching engine (`placed + latency`).
    #[serde(default = "default_true")]
    pub simulate_alo_reject: bool,
    #[serde(default)]
    pub allow_strict_book_cross: bool,
    /// Optional compact tick+trade tape output path for offline A/B replay (`""` disables).
    #[serde(default)]
    pub record_tape_path: String,
    /// Max recorded tape file size in MB before rotating (prevents unbounded disk growth).
    #[serde(default = "default_tape_max_mb")]
    pub record_tape_max_mb: u64,
}

/// Optional experiment applied only after mode selection. It cannot raise size limits.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ShadowProfile {
    pub io_edge_bps: f64,
    pub io_step_inside_spread_bps: f64,
    pub io_exit_start_sec: f64,
    pub io_exit_full_sec: f64,
    pub alt_size_fraction: f64,
    #[serde(default)]
    pub alt_flow_window_sec: u32,
    pub alt_max_dislocation_bps: f64,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TrackConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// When true, operates in `0x7ec66f20` outer-layer Spike-Catcher mode:
    /// opens `spike_entry_offset_bps` outside Fair Value and unwinds tightly near Fair Value!
    #[serde(default)]
    pub spike_catcher: bool,
    pub clip_notional_usd: f64,
    pub max_sym_notional_usd: f64,
    pub min_entry_spread_bps: f64,
    pub min_half_spread_bps: f64,
    #[serde(default = "default_spike_offset")]
    pub spike_entry_offset_bps: f64,
    /// Event-driven spike arming threshold (bps) matching `0x7ec66f20`:
    /// `0.0` = legacy 24/7 resting outer net; `> 0.0` = 0 resting orders in quiet time (`spike_standby`),
    /// arms ONLY the fade side when a sudden `>= spike_arm_bps` dislocation/burst occurs!
    #[serde(default)]
    pub spike_arm_bps: f64,
    /// Duration (ms) a fade side remains armed after a spike trigger fires.
    #[serde(default = "default_spike_arm_ttl_ms")]
    pub spike_arm_ttl_ms: i64,
    /// Per-track Tier-1 profit-lock Taker exit timer (seconds, e.g. `15.0` on spike tracks):
    /// if `hold_sec >= soft_time_stop_sec && upnl_bps >= taker_fee_bps`, lock profit immediately.
    /// `<= 0.0` disables.
    #[serde(default)]
    pub soft_time_stop_sec: f64,
    /// Per-track hard Taker time-stop (seconds, e.g. `30.0` on spike tracks matching `0x7ec66f20`;
    /// `0.0` falls back to `risk.max_hold_sec`, keeping `io-maker` 100% pure Maker).
    #[serde(default)]
    pub max_hold_sec: f64,
    #[serde(default = "default_exit_edge")]
    pub exit_target_edge_bps: f64,
    /// Additional monotonic exit aggressiveness (in bps) applied as `exit_urgency: 0 -> 1`
    /// so negative `exit_target_edge_bps` gets MORE aggressive over time, never more conservative!
    #[serde(default = "default_exit_urgency_extra")]
    pub exit_urgency_extra_bps: f64,
    /// Dedicated faster requote interval (ms) when actively unwinding inventory (`0` = default 400ms).
    #[serde(default = "default_exit_min_requote_ms")]
    pub exit_min_requote_ms: i64,
    /// Dedicated tighter requote deadband (bps) when actively unwinding inventory.
    #[serde(default = "default_exit_deadband_bps")]
    pub exit_deadband_bps: f64,
    pub edge_bps: f64,
    pub vol_mult: f64,
    pub step_inside_spread_bps: f64,
    pub inv_skew_bps: f64,
    pub exit_tighten_start_sec: f64,
    pub exit_tighten_full_sec: f64,
    pub toxic_pull_bps: f64,
    pub toxic_cooldown_ms: i64,
    #[serde(default = "default_post_fill_cd")]
    pub post_fill_cooldown_ms: i64,
    /// Pause new opening quotes if `|maker_mid / fair_px - 1| > max_dislocation_bps` (0 = disabled).
    #[serde(default)]
    pub max_dislocation_bps: f64,
    pub min_requote_ms: i64,
    pub requote_deadband_bps: f64,
    /// Optional per-track hard stop-loss override in bps (`0.0` = fall back to `risk.hard_stop_loss_bps`).
    #[serde(default)]
    pub hard_stop_loss_bps: f64,
    /// On external-leader `spike_catcher` tracks (`alt-spike`), allow passive #1 front-of-queue
    /// Maker take-profit once `hold_sec >= spike_tp_foq_after_sec` and BBO covers 2*maker_fee + margin,
    /// avoiding 15s `soft_time_lock` Taker exits (`0.0` = disabled, wait for full leader fair catch-up).
    #[serde(default)]
    pub spike_tp_foq_after_sec: f64,
    /// When `true` on an external-leader `spike_catcher` track (`alt-spike`), arm on BOTH
    /// HL thin-book sweeps AND sudden Leader-lead / Maker-lag dislocations (matching `0x7ec66f20`),
    /// clear stale opposite-side toxic cooldown on leader reversal, and step to front-of-queue PostOnly.
    #[serde(default)]
    pub leader_lag_capture: bool,
    /// Multi-level passive grid depth per side (`1` = standard single-slot BBO quoting;
    /// `> 1` = layered wide-spread passive grid matching `0x215df04b`'s `io:PRL` ladder).
    #[serde(default = "default_grid_levels")]
    pub grid_levels: usize,
    /// Starting offset from fair value (bps) for Level 0 when `grid_levels > 1`.
    #[serde(default)]
    pub grid_start_bps: f64,
    /// Base spacing (bps) between successive grid levels (widens geometrically outward).
    #[serde(default)]
    pub grid_step_bps: f64,
    pub basis_fast_halflife_sec: f64,
    pub basis_slow_halflife_sec: f64,
    pub symbols: Vec<String>,
    /// Optional mapping from Maker canonical symbol -> Leader canonical symbol (e.g. ANTH -> ANT).
    #[serde(default)]
    pub leader_overrides: HashMap<String, String>,
}

fn default_shadow_capital() -> f64 { 3500.0 }
fn default_state_path() -> String { "logs/mm/state.json".into() }
fn default_fills_path() -> String { "logs/mm/fills.jsonl".into() }
fn default_equity_path() -> String { "logs/mm/equity.jsonl".into() }
fn default_status_interval() -> u64 { 30 }
fn default_state_flush_ms() -> u64 { 2000 }
fn default_equity_flush_sec() -> u64 { 60 }
fn default_daily_loss() -> f64 { 45.0 }
fn default_gross_notional() -> f64 { 3500.0 }
fn default_stale_ms() -> i64 { 6000 }
fn default_hard_stop_bps() -> f64 { 75.0 }
fn default_hard_stop_cd_sec() -> i64 { 600 }
fn default_poll_sec() -> u64 { 15 }
fn default_soft_pct() -> f64 { 0.80 }
fn default_hard_reserve() -> u64 { 300 }
fn default_throttle_mult() -> f64 { 3.0 }
fn default_latency_ms() -> i64 { 18 }
fn default_cancel_latency_ms() -> i64 { 18 }
fn default_queue_frac() -> f64 { 1.0 }
fn default_trade_through_cap() -> f64 { 1.0 }
fn default_tape_max_mb() -> u64 { 64 }
fn default_spike_offset() -> f64 { 9.0 }
fn default_spike_arm_ttl_ms() -> i64 { 8_000 }
fn default_exit_edge() -> f64 { 0.40 }
fn default_exit_urgency_extra() -> f64 { 1.0 }
fn default_exit_min_requote_ms() -> i64 { 400 }
fn default_exit_deadband_bps() -> f64 { 0.60 }
fn default_post_fill_cd() -> i64 { 3000 }
fn default_grid_levels() -> usize { 1 }
fn default_true() -> bool { true }

fn default_disabled_track() -> TrackConfig {
    TrackConfig {
        enabled: false,
        spike_catcher: true,
        clip_notional_usd: 150.0,
        max_sym_notional_usd: 450.0,
        min_entry_spread_bps: 0.0,
        min_half_spread_bps: 0.80,
        spike_entry_offset_bps: 7.5,
        spike_arm_bps: 0.0,
        spike_arm_ttl_ms: 8_000,
        soft_time_stop_sec: 0.0,
        max_hold_sec: 0.0,
        exit_target_edge_bps: 0.40,
        exit_urgency_extra_bps: 1.0,
        exit_min_requote_ms: 400,
        exit_deadband_bps: 0.60,
        edge_bps: 0.40,
        vol_mult: 1.0,
        step_inside_spread_bps: 2.2,
        inv_skew_bps: 3.0,
        exit_tighten_start_sec: 12.0,
        exit_tighten_full_sec: 75.0,
        toxic_pull_bps: 3.5,
        toxic_cooldown_ms: 2000,
        post_fill_cooldown_ms: 4000,
        max_dislocation_bps: 0.0,
        min_requote_ms: 1200,
        requote_deadband_bps: 2.5,
        hard_stop_loss_bps: 0.0,
        spike_tp_foq_after_sec: 0.0,
        leader_lag_capture: false,
        grid_levels: 1,
        grid_start_bps: 0.0,
        grid_step_bps: 0.0,
        basis_fast_halflife_sec: 15.0,
        basis_slow_halflife_sec: 90.0,
        symbols: vec![],
        leader_overrides: HashMap::new(),
    }
}

impl MmConfig {
    pub fn for_shadow(&self) -> Result<Self> {
        let mut cfg = self.clone();
        if let Some(p) = &self.shadow.profile {
            anyhow::ensure!(
                p.alt_size_fraction > 0.0 && p.alt_size_fraction <= 1.0
                    && p.io_exit_start_sec >= 0.0 && p.io_exit_full_sec > p.io_exit_start_sec
                    && p.io_exit_full_sec.is_finite()
                    && [p.io_edge_bps, p.io_step_inside_spread_bps, p.alt_max_dislocation_bps]
                        .iter().all(|x| x.is_finite() && *x > 0.0),
                "invalid shadow-only profile"
            );
            cfg.track_io.edge_bps = p.io_edge_bps;
            cfg.track_io.step_inside_spread_bps = p.io_step_inside_spread_bps;
            cfg.track_io.exit_tighten_start_sec = p.io_exit_start_sec;
            cfg.track_io.exit_tighten_full_sec = p.io_exit_full_sec;
            cfg.track_alt.clip_notional_usd *= p.alt_size_fraction;
            cfg.track_alt.max_sym_notional_usd *= p.alt_size_fraction;
            if p.alt_flow_window_sec > 0 {
                anyhow::ensure!(p.alt_flow_window_sec <= 600, "shadow flow window exceeds 10 minutes");
                cfg.shadow.alt_flow = Some((
                    i64::from(p.alt_flow_window_sec) * 1000,
                    cfg.track_alt.clip_notional_usd,
                ));
            }
            cfg.track_alt.max_dislocation_bps = if self.track_alt.max_dislocation_bps > 0.0 {
                p.alt_max_dislocation_bps.min(self.track_alt.max_dislocation_bps)
            } else {
                p.alt_max_dislocation_bps
            };
        }
        Ok(cfg)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read MM config {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse MM config {}", path.display()))?;
        Ok(cfg)
    }
}
