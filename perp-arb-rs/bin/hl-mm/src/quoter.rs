use crate::config::{RiskConfig, TrackConfig};
use arb_core::{BboSnapshot, InstrumentSpec, Side};
use std::collections::VecDeque;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    IoMaker,
    IoGrid,
    AltSpike,
    XyzSpike,
    ArcusSpike,
    BulkMaker,
}

impl TrackKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            TrackKind::IoMaker => "io-maker",
            TrackKind::IoGrid => "io-grid",
            TrackKind::AltSpike => "alt-spike",
            TrackKind::XyzSpike => "xyz-spike",
            TrackKind::ArcusSpike => "arcus-spike",
            TrackKind::BulkMaker => "bulk-maker",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct QuoteSideTarget {
    pub price: f64,
    pub qty: f64,
    pub reduce_only: bool,
}

#[derive(Debug, Clone)]
pub struct QuoteDecision {
    pub fair_px: f64,
    pub basis_bps: f64,
    #[allow(dead_code)]
    pub leader_jump_bps: f64,
    pub vol_bps: f64,
    pub bid: Option<QuoteSideTarget>,
    pub ask: Option<QuoteSideTarget>,
    /// Additional outer passive grid levels beyond L0 (`bid`/`ask`) when `cfg.grid_levels > 1`.
    pub extra_bids: Vec<QuoteSideTarget>,
    pub extra_asks: Vec<QuoteSideTarget>,
    /// True when Toxic-Pull triggered -> bypass requote debounce immediately!
    pub urgent_cancel_bid: bool,
    pub urgent_cancel_ask: bool,
    /// True ONLY when extreme hard stop-loss (or optional max_hold_sec > 0) breached
    pub emergency_flatten: Option<(Side, f64, f64)>,
    pub status_note: &'static str,
}

/// Per-symbol online microstructure state:
/// - Ratio-normalized dual-EWMA (`ln(maker / leader)`), seamlessly supporting BOTH 1:1 pairs
///   (`io:NVDA / xyz:NVDA`) AND share-scaled pairs (`io:ANTH $2,786 / xyz:ANT $158`).
/// - Self-anchored robust clamped micro-EMA for `xyz-spike` (single-tick jumps clamped so
///   thin-book sweeps do NOT drag fair value away!).
/// - Multi-horizon Leader toxic-jump detector (250ms & 1500ms).
/// - Post-fill same-side cooldown to prevent close+flip double-taps on a single sweep.
/// - Realized 15s markout tracker for adaptive adverse-selection widening.
#[derive(Debug, Clone)]
pub struct SymbolSignalState {
    /// Dual-EWMA of `ln(maker_mid / leader_mid)` (for external-leader tracks)
    pub log_ratio_fast: f64,
    pub log_ratio_slow: f64,
    pub ratio_init: bool,
    pub last_ratio_ts_ms: i64,

    /// Self-anchored robust clamped EMA of Maker mid (for `xyz-spike` / `io-grid` self-anchored tracks)
    pub self_ema_fast: f64,
    pub self_ema_slow: f64,
    pub self_ema_init: bool,
    pub last_self_ts_ms: i64,
    /// Persistent regime-shift tracker: if live mid stays >15bp on the same side of `self_ema_fast`
    /// for >=20s, release the ±6bp outlier clamp so genuine price steps converge in ~20s instead of 70m!
    pub self_diverge_since_ms: i64,
    pub self_diverge_sign: i8,

    pub last_leader_px: f64,
    pub last_leader_ts_ms: i64,
    pub vol_ewma_bps: f64,

    leader_hist: VecDeque<(i64, f64)>,
    maker_hist: VecDeque<(i64, f64)>,
    pub first_maker_ts_ms: i64,
    /// Event-driven spike-fade arming deadlines (only used when `cfg.spike_arm_bps > 0.0`)
    pub armed_bid_until_ms: i64,
    pub armed_ask_until_ms: i64,

    pub bid_toxic_until_ms: i64,
    pub ask_toxic_until_ms: i64,

    /// Post-fill same-side opening cooldown deadlines
    pub bid_fill_cd_until_ms: i64,
    pub ask_fill_cd_until_ms: i64,
    /// Symbol-wide opening freeze after a hard-stop flatten (prevents re-entering a directional squeeze!)
    pub hard_stop_until_ms: i64,

    pub markout_15s_ewma_bps: f64,
    pub markout_samples: u64,
}

impl Default for SymbolSignalState {
    fn default() -> Self {
        Self {
            log_ratio_fast: 0.0,
            log_ratio_slow: 0.0,
            ratio_init: false,
            last_ratio_ts_ms: 0,
            self_ema_fast: 0.0,
            self_ema_slow: 0.0,
            self_ema_init: false,
            last_self_ts_ms: 0,
            self_diverge_since_ms: 0,
            self_diverge_sign: 0,
            last_leader_px: 0.0,
            last_leader_ts_ms: 0,
            vol_ewma_bps: 0.0,
            leader_hist: VecDeque::with_capacity(64),
            maker_hist: VecDeque::with_capacity(64),
            first_maker_ts_ms: 0,
            armed_bid_until_ms: 0,
            armed_ask_until_ms: 0,
            bid_toxic_until_ms: 0,
            ask_toxic_until_ms: 0,
            bid_fill_cd_until_ms: 0,
            ask_fill_cd_until_ms: 0,
            hard_stop_until_ms: 0,
            markout_15s_ewma_bps: 0.0,
            markout_samples: 0,
        }
    }
}

impl SymbolSignalState {
    pub fn on_leader_tick(&mut self, leader_px: f64, now_ms: i64, cfg: &TrackConfig) -> f64 {
        if leader_px <= 0.0 || !leader_px.is_finite() {
            return 0.0;
        }
        if self.last_leader_px > 0.0 && now_ms > self.last_leader_ts_ms {
            let ret_bps = ((leader_px / self.last_leader_px) - 1.0).abs() * 1e4;
            let dt_s = ((now_ms - self.last_leader_ts_ms) as f64 / 1000.0).min(30.0);
            let alpha = 1.0 - (-dt_s / 25.0).exp();
            let clamped = ret_bps.min(40.0);
            self.vol_ewma_bps = (1.0 - alpha) * self.vol_ewma_bps + alpha * clamped;
        }
        self.last_leader_px = leader_px;
        self.last_leader_ts_ms = now_ms;

        let should_push = self
            .leader_hist
            .back()
            .map(|&(t, _)| now_ms - t >= 25)
            .unwrap_or(true);
        if should_push {
            self.leader_hist.push_back((now_ms, leader_px));
        }
        while let Some(&(t, _)) = self.leader_hist.front() {
            if now_ms - t > 2500 {
                self.leader_hist.pop_front();
            } else {
                break;
            }
        }

        let jump_250 = self.signed_jump_bps(leader_px, now_ms, 250);
        let jump_1500 = if cfg.leader_lag_capture {
            self.signed_impulse_bps(leader_px, now_ms, 1500)
        } else {
            self.signed_jump_bps(leader_px, now_ms, 1500)
        };
        let jump = if jump_250.abs() >= jump_1500.abs() {
            jump_250
        } else {
            jump_1500
        };

        if jump <= -cfg.toxic_pull_bps {
            self.bid_toxic_until_ms = self.bid_toxic_until_ms.max(now_ms + cfg.toxic_cooldown_ms);
            if cfg.leader_lag_capture {
                // Leader just dumped sharply — Ask is now the favorable side, clear stale ask_toxic!
                self.ask_toxic_until_ms = 0;
            }
        }
        if jump >= cfg.toxic_pull_bps {
            self.ask_toxic_until_ms = self.ask_toxic_until_ms.max(now_ms + cfg.toxic_cooldown_ms);
            if cfg.leader_lag_capture {
                // Leader just surged sharply — Bid is now the favorable side, clear stale bid_toxic!
                self.bid_toxic_until_ms = 0;
            }
        }
        jump
    }

    /// Arm immediately on the millisecond the external Leader surges/dumps while Maker lags behind
    /// (`0x7ec66f20` HL-Main crypto lag capture: e.g. Binance jumps +25bp while HL still sits -20bp cheap!).
    pub fn on_leader_lag_check(
        &mut self,
        maker_px: f64,
        leader_px: f64,
        leader_jump_bps: f64,
        now_ms: i64,
        cfg: &TrackConfig,
    ) {
        if !(cfg.leader_lag_capture && cfg.spike_catcher && cfg.spike_arm_bps > 0.0) {
            return;
        }
        if !self.ratio_init || maker_px <= 0.0 || leader_px <= 0.0 {
            return;
        }
        if self.first_maker_ts_ms == 0 || now_ms - self.first_maker_ts_ms < 2_000 {
            return;
        }
        let fair_px = leader_px * self.effective_ratio();
        if fair_px <= 0.0 || !fair_px.is_finite() {
            return;
        }
        let disloc_bps = (maker_px / fair_px - 1.0) * 1e4;
        if cfg.max_dislocation_bps > 0.0 && disloc_bps.abs() > cfg.max_dislocation_bps {
            return;
        }
        let ttl = cfg.spike_arm_ttl_ms.max(1_000);
        let jump_req = cfg.spike_arm_bps * 0.60;
        if disloc_bps <= -cfg.spike_arm_bps && leader_jump_bps >= jump_req {
            self.armed_bid_until_ms = self.armed_bid_until_ms.max(now_ms + ttl);
            self.bid_toxic_until_ms = 0;
        } else if disloc_bps >= cfg.spike_arm_bps && leader_jump_bps <= -jump_req {
            self.armed_ask_until_ms = self.armed_ask_until_ms.max(now_ms + ttl);
            self.ask_toxic_until_ms = 0;
        }
    }

    /// Update robust clamped self-EMA for self-anchored Spike-Catcher markets (`xyz-spike`).
    /// Single-tick surprises are clamped to `±6bp` around slow EMA so a 15bp thin-book sweep
    /// does NOT drag fair value away — letting us catch the spike and close on mean-reversion!
    pub fn on_self_mid_tick(&mut self, mid_px: f64, now_ms: i64, cfg: &TrackConfig) {
        if mid_px <= 0.0 || !mid_px.is_finite() {
            return;
        }
        if !self.self_ema_init {
            self.self_ema_fast = mid_px;
            self.self_ema_slow = mid_px;
            self.self_ema_init = true;
            self.last_self_ts_ms = now_ms;
            self.last_leader_px = mid_px;
            self.last_leader_ts_ms = now_ms;
            return;
        }
        let dt_ms = (now_ms - self.last_self_ts_ms).max(1);
        let dt_s = (dt_ms as f64 / 1000.0).min(60.0);
        self.last_self_ts_ms = now_ms;

        // Track short-term volatility from raw mid moves
        if self.last_leader_px > 0.0 {
            let ret_bps = ((mid_px / self.last_leader_px) - 1.0).abs() * 1e4;
            let av = 1.0 - (-dt_s / 25.0).exp();
            self.vol_ewma_bps = (1.0 - av) * self.vol_ewma_bps + av * ret_bps.min(35.0);
        }
        self.last_leader_px = mid_px;
        self.last_leader_ts_ms = now_ms;

        // Clamp transient sweeps (<20s) to ±6bp from fast EMA so thin-book sweeps don't pollute fair value.
        // If live mid stays persistently >15bp on the same side for >=20s, it is a genuine market regime
        // shift (not a 2s sweep): release the clamp and accelerate convergence so fair_px catches up!
        let diff_bps = if self.self_ema_fast > 0.0 {
            ((mid_px / self.self_ema_fast) - 1.0) * 1e4
        } else {
            0.0
        };
        if diff_bps.abs() <= 15.0 {
            self.self_diverge_since_ms = 0;
            self.self_diverge_sign = 0;
        } else {
            let sign: i8 = if diff_bps > 0.0 { 1 } else { -1 };
            if sign != self.self_diverge_sign || self.self_diverge_since_ms == 0 {
                self.self_diverge_sign = sign;
                self.self_diverge_since_ms = now_ms;
            }
        }
        let persistent_shift = self.self_diverge_since_ms > 0
            && (now_ms - self.self_diverge_since_ms) >= 20_000;

        let robust_px = if persistent_shift {
            mid_px
        } else {
            let lo = self.self_ema_fast * (1.0 - 6.0e-4);
            let hi = self.self_ema_fast * (1.0 + 6.0e-4);
            mid_px.max(lo).min(hi)
        };

        let eff_fast_hl = if persistent_shift {
            cfg.basis_fast_halflife_sec.min(12.0).max(5.0)
        } else {
            cfg.basis_fast_halflife_sec.max(5.0)
        };
        let eff_slow_hl = if persistent_shift {
            cfg.basis_slow_halflife_sec.min(30.0).max(15.0)
        } else {
            cfg.basis_slow_halflife_sec.max(20.0)
        };
        let af = 1.0 - (-dt_s * std::f64::consts::LN_2 / eff_fast_hl).exp();
        let asw = 1.0 - (-dt_s * std::f64::consts::LN_2 / eff_slow_hl).exp();
        self.self_ema_fast = (1.0 - af) * self.self_ema_fast + af * robust_px;
        self.self_ema_slow = (1.0 - asw) * self.self_ema_slow + asw * robust_px;
    }

    /// Re-anchor self-EMA immediately to live market mid (e.g. after a hard-stop regime break)
    /// so post-cooldown quoting never uses a stale pre-crash price level.
    pub fn reset_self_ema(&mut self, mid_px: f64, now_ms: i64) {
        if mid_px > 0.0 && mid_px.is_finite() {
            self.self_ema_fast = mid_px;
            self.self_ema_slow = mid_px;
            self.self_ema_init = true;
            self.last_self_ts_ms = now_ms;
            self.self_diverge_since_ms = 0;
            self.self_diverge_sign = 0;
        }
    }

    pub fn self_fair_px(&self) -> f64 {
        if self.self_ema_init {
            0.65 * self.self_ema_fast + 0.35 * self.self_ema_slow
        } else {
            self.last_leader_px
        }
    }

    fn signed_maker_jump_bps(&self, cur_px: f64, now_ms: i64, window_ms: i64) -> f64 {
        let cutoff = now_ms - window_ms;
        for &(t, px) in &self.maker_hist {
            if t >= cutoff && px > 0.0 {
                return (cur_px / px - 1.0) * 1e4;
            }
        }
        0.0
    }

    /// Update rolling Maker mid history and evaluate event-driven spike-fade arming (`0x7ec66f20` mode).
    /// Must be called BEFORE `update_ratio` / `on_self_mid_tick` so sudden sweeps are measured against
    /// pre-spike fair value!
    pub fn on_maker_tick(
        &mut self,
        maker_px: f64,
        fair_px: f64,
        now_ms: i64,
        has_external_leader: bool,
        cfg: &TrackConfig,
    ) {
        if maker_px <= 0.0 || !maker_px.is_finite() {
            return;
        }
        if self.first_maker_ts_ms == 0 {
            self.first_maker_ts_ms = now_ms;
        }
        let should_push = self
            .maker_hist
            .back()
            .map(|&(t, _)| now_ms - t >= 50)
            .unwrap_or(true);
        if should_push {
            self.maker_hist.push_back((now_ms, maker_px));
        }
        while let Some(&(t, _)) = self.maker_hist.front() {
            if now_ms - t > 5_000 {
                self.maker_hist.pop_front();
            } else {
                break;
            }
        }

        if !(cfg.spike_catcher && cfg.spike_arm_bps > 0.0) {
            return;
        }
        // Require >=2s warmup & initialized fair estimator so boot ticks never false-arm
        if now_ms - self.first_maker_ts_ms < 2_000 || fair_px <= 0.0 || !fair_px.is_finite() {
            return;
        }
        if has_external_leader && !self.ratio_init {
            return;
        }
        if !has_external_leader && !self.self_ema_init {
            return;
        }

        let disloc_bps = (maker_px / fair_px - 1.0) * 1e4;
        if cfg.max_dislocation_bps > 0.0 && disloc_bps.abs() > cfg.max_dislocation_bps {
            return;
        }
        let ttl = cfg.spike_arm_ttl_ms.max(1_000);
        // Require BOTH dislocation vs Fair Value AND a fast <=3s Maker jump in the same direction
        // for BOTH external-leader (`alt-spike`) and self-anchored (`xyz-spike`) tracks:
        // prevents persistent cross-exchange basis drift (e.g. MOVE/FOGO 12-25bp basis) from
        // staying permanently armed and burning quota without a real sweep!
        let j500 = self.signed_maker_jump_bps(maker_px, now_ms, 500);
        let j3000 = self.signed_maker_jump_bps(maker_px, now_ms, 3_000);
        let self_jump = if j500.abs() >= j3000.abs() { j500 } else { j3000 };
        let leader_jump = if has_external_leader && cfg.leader_lag_capture {
            self.current_leader_jump_bps(now_ms)
        } else {
            0.0
        };
        let jump_req = cfg.spike_arm_bps * 0.60;
        if disloc_bps >= cfg.spike_arm_bps
            && (self_jump >= jump_req || (cfg.leader_lag_capture && leader_jump <= -jump_req))
        {
            self.armed_ask_until_ms = self.armed_ask_until_ms.max(now_ms + ttl);
            if cfg.leader_lag_capture && leader_jump <= -jump_req {
                self.ask_toxic_until_ms = 0;
            }
        } else if disloc_bps <= -cfg.spike_arm_bps
            && (self_jump <= -jump_req || (cfg.leader_lag_capture && leader_jump >= jump_req))
        {
            self.armed_bid_until_ms = self.armed_bid_until_ms.max(now_ms + ttl);
            if cfg.leader_lag_capture && leader_jump >= jump_req {
                self.bid_toxic_until_ms = 0;
            }
        }
    }

    pub fn disarm(&mut self) {
        self.armed_bid_until_ms = 0;
        self.armed_ask_until_ms = 0;
    }

    fn signed_jump_bps(&self, cur_px: f64, now_ms: i64, window_ms: i64) -> f64 {
        let cutoff = now_ms - window_ms;
        for &(t, px) in &self.leader_hist {
            if t >= cutoff && px > 0.0 {
                return (cur_px / px - 1.0) * 1e4;
            }
        }
        0.0
    }

    /// Detect true directional impulse over `[now_ms - window_ms, now_ms)` including V-bounces
    /// (`high -> low -> bounce`) and inverted-V dumps (`low -> high -> drop`).
    fn signed_impulse_bps(&self, cur_px: f64, now_ms: i64, window_ms: i64) -> f64 {
        let cutoff = now_ms - window_ms;
        let mut min_px = f64::INFINITY;
        let mut min_t = 0i64;
        let mut max_px = 0.0f64;
        let mut max_t = 0i64;
        for &(t, px) in &self.leader_hist {
            if t >= cutoff && t < now_ms && px > 0.0 {
                if px <= min_px {
                    min_px = px;
                    min_t = t;
                }
                if px >= max_px {
                    max_px = px;
                    max_t = t;
                }
            }
        }
        if !min_px.is_finite() || max_px <= 0.0 {
            return 0.0;
        }
        let up_from_min = (cur_px / min_px - 1.0) * 1e4;
        let dn_from_max = (cur_px / max_px - 1.0) * 1e4;
        if up_from_min > 0.0 && dn_from_max >= 0.0 {
            up_from_min
        } else if dn_from_max < 0.0 && up_from_min <= 0.0 {
            dn_from_max
        } else if min_t >= max_t && up_from_min > 0.0 {
            up_from_min
        } else if max_t > min_t && dn_from_max < 0.0 {
            dn_from_max
        } else if up_from_min.abs() >= dn_from_max.abs() {
            up_from_min
        } else {
            dn_from_max
        }
    }

    /// Update ratio-normalized dual-EWMA (`ln(maker_px / leader_px)`).
    /// Handles BOTH 1:1 pairs (`NVDA`) AND scaled share pairs (`io:ANTH` ~$2786 vs `xyz:ANT` ~$158)!
    pub fn update_ratio(&mut self, maker_px: f64, leader_px: f64, now_ms: i64, cfg: &TrackConfig) {
        if maker_px <= 0.0 || leader_px <= 0.0 || !maker_px.is_finite() || !leader_px.is_finite() {
            return;
        }
        let lr = (maker_px / leader_px).ln();
        if !lr.is_finite() {
            return;
        }
        if !self.ratio_init {
            self.log_ratio_fast = lr;
            self.log_ratio_slow = lr;
            self.ratio_init = true;
            self.last_ratio_ts_ms = now_ms;
            return;
        }
        let dt_s = ((now_ms - self.last_ratio_ts_ms).max(1) as f64 / 1000.0).min(60.0);
        self.last_ratio_ts_ms = now_ms;
        // Clamp surprise to ±25bp in log space so temporary Maker sweeps don't drag fair price
        let bounded = lr
            .max(self.log_ratio_slow - 0.0025)
            .min(self.log_ratio_slow + 0.0025);
        let af = 1.0 - (-dt_s * std::f64::consts::LN_2 / cfg.basis_fast_halflife_sec.max(2.0)).exp();
        let asw = 1.0 - (-dt_s * std::f64::consts::LN_2 / cfg.basis_slow_halflife_sec.max(10.0)).exp();
        self.log_ratio_fast = (1.0 - af) * self.log_ratio_fast + af * bounded;
        self.log_ratio_slow = (1.0 - asw) * self.log_ratio_slow + asw * bounded;
    }

    pub fn effective_ratio(&self) -> f64 {
        (0.70 * self.log_ratio_fast + 0.30 * self.log_ratio_slow).exp()
    }

    pub fn record_fill_cooldown(&mut self, side: Side, now_ms: i64, cooldown_ms: i64) {
        if cooldown_ms <= 0 {
            return;
        }
        match side {
            Side::Buy => {
                self.bid_fill_cd_until_ms = self.bid_fill_cd_until_ms.max(now_ms + cooldown_ms);
            }
            Side::Sell => {
                self.ask_fill_cd_until_ms = self.ask_fill_cd_until_ms.max(now_ms + cooldown_ms);
            }
        }
    }

    pub fn record_hard_stop(&mut self, now_ms: i64, cooldown_sec: i64) {
        if cooldown_sec > 0 {
            self.hard_stop_until_ms = self.hard_stop_until_ms.max(now_ms + cooldown_sec * 1000);
        }
    }

    pub fn record_markout_15s(&mut self, markout_bps: f64) {
        if !markout_bps.is_finite() {
            return;
        }
        let clamped = markout_bps.max(-50.0).min(50.0);
        if self.markout_samples == 0 {
            self.markout_15s_ewma_bps = clamped;
        } else {
            self.markout_15s_ewma_bps = 0.85 * self.markout_15s_ewma_bps + 0.15 * clamped;
        }
        self.markout_samples += 1;
    }

    pub fn current_leader_jump_bps(&self, now_ms: i64) -> f64 {
        if self.last_leader_px <= 0.0 {
            return 0.0;
        }
        let j1 = self.signed_jump_bps(self.last_leader_px, now_ms, 250);
        let j2 = self.signed_impulse_bps(self.last_leader_px, now_ms, 1500);
        if j1.abs() >= j2.abs() { j1 } else { j2 }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PositionView {
    pub qty: f64,
    pub avg_entry_px: f64,
    pub open_ts_ms: i64,
}

/// Core v2 Pure-Maker Quote Engine:
/// - Mode A (`!cfg.spike_catcher`, `0x215df04b` io-maker): ratio-normalized fair value, tight toxic-pull,
///   100% pure-Maker fair-anchored passive unwind (0 Taker timeout flatten).
/// - Mode B (`cfg.spike_catcher`, `0x7ec66f20` alt-spike & xyz-spike): outer-layer resting Maker quotes
///   `spike_entry_offset_bps` outside Fair Value to catch thin-book sweeps, then immediate fast
///   mean-reversion passive unwind right at Fair Value (`2~15s` hold, 5-10x lower HL quota burn!).
#[allow(clippy::too_many_arguments)]
pub fn compute_quote(
    now_ms: i64,
    maker_bbo: &BboSnapshot,
    leader_bbo_opt: Option<&BboSnapshot>,
    spec: &InstrumentSpec,
    sig: &SymbolSignalState,
    pos: PositionView,
    total_gross_notional_usd: f64,
    quota_pause_entries: bool,
    daily_halted: bool,
    cfg: &TrackConfig,
    risk: &RiskConfig,
) -> QuoteDecision {
    let maker_mid = maker_bbo.mid;
    let (fair_px, basis_bps) = match leader_bbo_opt {
        Some(lb) => {
            let lpx = lb.microprice;
            let fair = if sig.ratio_init {
                lpx * sig.effective_ratio()
            } else {
                maker_mid
            };
            // Dislocation of live Maker mid vs Fair Value (in bps)
            let disloc_bps = if fair > 0.0 {
                (maker_mid / fair - 1.0) * 1e4
            } else {
                0.0
            };
            (fair, disloc_bps)
        }
        None => {
            let fair = if sig.self_ema_init {
                sig.self_fair_px()
            } else {
                maker_mid
            };
            let disloc_bps = if fair > 0.0 {
                (maker_mid / fair - 1.0) * 1e4
            } else {
                0.0
            };
            (fair, disloc_bps)
        }
    };

    let leader_jump = sig.current_leader_jump_bps(now_ms);
    let vol_bps = sig.vol_ewma_bps;

    let pos_notional = pos.qty * maker_mid;
    let abs_pos_notional = pos_notional.abs();
    let has_pos = abs_pos_notional >= spec.min_notional * 0.5 && pos.qty.abs() >= spec.min_base;
    let hold_sec = if has_pos && pos.open_ts_ms > 0 {
        ((now_ms - pos.open_ts_ms).max(0) as f64) / 1000.0
    } else {
        0.0
    };

    // 1. Extreme tail-risk hard stop-loss & per-track 2-tier time stops (`0x7ec66f20`: 15s lock + 30s hard cut)
    if has_pos && pos.avg_entry_px > 0.0 {
        let upnl_bps = if pos.qty > 0.0 {
            (maker_bbo.bid_px / pos.avg_entry_px - 1.0) * 1e4
        } else {
            (1.0 - maker_bbo.ask_px / pos.avg_entry_px) * 1e4
        };
        let eff_max_hold = if cfg.max_hold_sec > 0.0 {
            cfg.max_hold_sec
        } else {
            risk.max_hold_sec
        };
        let eff_hard_stop = if cfg.hard_stop_loss_bps > 0.0 {
            cfg.hard_stop_loss_bps
        } else {
            risk.hard_stop_loss_bps
        };
        let hit_hard_stop = eff_hard_stop > 0.0 && upnl_bps <= -eff_hard_stop;
        // Require covering BOTH entry Maker fee AND exit Taker fee so 15s lock is strictly net-positive!
        let hit_soft_time = cfg.soft_time_stop_sec > 0.0
            && hold_sec >= cfg.soft_time_stop_sec
            && upnl_bps >= spec.maker_fee_bps + spec.taker_fee_bps;
        let hit_max_hold = eff_max_hold > 0.0 && hold_sec >= eff_max_hold;
        if hit_hard_stop || hit_soft_time || hit_max_hold {
            let close_side = if pos.qty > 0.0 { Side::Sell } else { Side::Buy };
            let slip_px = match close_side {
                Side::Sell => spec.round_price(maker_bbo.bid_px * 0.996, false),
                Side::Buy => spec.round_price(maker_bbo.ask_px * 1.004, true),
            };
            let close_qty = spec.floor_qty(pos.qty.abs());
            return QuoteDecision {
                fair_px,
                basis_bps,
                leader_jump_bps: leader_jump,
                vol_bps,
                bid: None,
                ask: None,
                extra_bids: Vec::new(),
                extra_asks: Vec::new(),
                urgent_cancel_bid: true,
                urgent_cancel_ask: true,
                emergency_flatten: if close_qty >= spec.min_base {
                    Some((close_side, close_qty, slip_px))
                } else {
                    None
                },
                status_note: if hit_hard_stop {
                    "hard_stop_flatten"
                } else if hit_max_hold {
                    "max_hold_flatten"
                } else {
                    "soft_time_lock"
                },
            };
        }
    }

    let bid_toxic = now_ms < sig.bid_toxic_until_ms;
    let ask_toxic = now_ms < sig.ask_toxic_until_ms;
    let bid_fill_cd = now_ms < sig.bid_fill_cd_until_ms;
    let ask_fill_cd = now_ms < sig.ask_fill_cd_until_ms;
    let hard_stop_frozen = now_ms < sig.hard_stop_until_ms;
    let dislocated = cfg.max_dislocation_bps > 0.0 && basis_bps.abs() > cfg.max_dislocation_bps;

    let spike_armed_mode = cfg.spike_catcher && cfg.spike_arm_bps > 0.0;
    let bid_armed = !spike_armed_mode || now_ms < sig.armed_bid_until_ms;
    let ask_armed = !spike_armed_mode || now_ms < sig.armed_ask_until_ms;

    // Never add to an already-underwater inventory (prevents doubling down into freight trains!).
    // On spike-catcher bursts (<3s old), tolerate up to -25bp so multi-tick fade layering can absorb
    // a fast sweep like `0x7ec66f20`, then tighten to -4bp after 3s.
    let underwater_pos = has_pos && pos.avg_entry_px > 0.0 && {
        let upnl_bps = if pos.qty > 0.0 {
            (maker_bbo.bid_px / pos.avg_entry_px - 1.0) * 1e4
        } else {
            (1.0 - maker_bbo.ask_px / pos.avg_entry_px) * 1e4
        };
        let limit = if cfg.spike_catcher && hold_sec < 3.0 {
            -25.0
        } else if cfg.grid_levels > 1 {
            -35.0
        } else {
            -4.0
        };
        upnl_bps < limit
    };

    // Adaptive adverse-selection widening only if realized 15s markout is persistently negative
    let adv_penalty_bps = if sig.markout_samples >= 5 && sig.markout_15s_ewma_bps < -0.5 {
        (-sig.markout_15s_ewma_bps * 0.50).min(6.0)
    } else {
        0.0
    };

    let q_raw = if cfg.max_sym_notional_usd > 0.0 {
        pos_notional / cfg.max_sym_notional_usd
    } else {
        0.0
    };
    let q = q_raw.max(-1.5).min(1.5);
    let reservation_px = fair_px * (1.0 - q * cfg.inv_skew_bps * 1e-4);

    let exit_urgency = if !has_pos || hold_sec <= cfg.exit_tighten_start_sec {
        0.0
    } else {
        let span = (cfg.exit_tighten_full_sec - cfg.exit_tighten_start_sec).max(1.0);
        ((hold_sec - cfg.exit_tighten_start_sec) / span).max(0.0).min(1.0)
    };

    let is_long = has_pos && pos.qty > 0.0;
    let is_short = has_pos && pos.qty < 0.0;

    let spread_ok_for_entry = maker_bbo.spread_bps >= cfg.min_entry_spread_bps;
    let portfolio_headroom =
        total_gross_notional_usd + cfg.clip_notional_usd <= risk.max_total_gross_notional_usd;
    let allow_open = !daily_halted
        && !quota_pause_entries
        && !hard_stop_frozen
        && !dislocated
        && !underwater_pos
        && spread_ok_for_entry
        && portfolio_headroom;

    // Opening side respects toxic-pull AND post-fill same-side cooldown;
    // Reducing exit side NEVER waits on fill cooldown and always unwinds passively!
    let want_bid = if is_short {
        !bid_toxic || exit_urgency >= 0.60
    } else {
        allow_open
            && bid_armed
            && !bid_toxic
            && !bid_fill_cd
            && (abs_pos_notional + cfg.clip_notional_usd <= cfg.max_sym_notional_usd + 1e-6)
    };
    let want_ask = if is_long {
        !ask_toxic || exit_urgency >= 0.60
    } else {
        allow_open
            && ask_armed
            && !ask_toxic
            && !ask_fill_cd
            && (abs_pos_notional + cfg.clip_notional_usd <= cfg.max_sym_notional_usd + 1e-6)
    };

    let tick = spec.effective_tick(maker_mid);

    // Strictly PostOnly clamp (< best_ask for Bid, > best_bid for Ask).
    // - On opening entries (`!is_exit`): spike-catcher never steps inside BBO; io-maker steps at most 1 tick inside BBO.
    // - On reducing exits (`is_exit`): when `allow_step` is true, allow `raw_px` (anchored to `fair_px + exit_off` or
    //   `reservation_px`) to price freely inside a wide spread down/up to the strict PostOnly boundary
    //   (`ask_px - tick` for exit Bid, `bid_px + tick` for exit Ask) so wide thin books don't trap exits 20bp off fair!
    let grid_mode = !cfg.spike_catcher && cfg.grid_levels > 1;
    let lag_front_step = cfg.spike_catcher
        && cfg.leader_lag_capture
        && spike_armed_mode
        && leader_bbo_opt.is_some();

    let calc_bid_px = |raw_px: f64, is_exit: bool| -> Option<f64> {
        let allow_step = tick > 0.0
            && if cfg.spike_catcher {
                (is_exit || lag_front_step) && maker_bbo.spread_bps >= cfg.step_inside_spread_bps
            } else if grid_mode {
                is_exit && maker_bbo.spread_bps >= cfg.step_inside_spread_bps
            } else {
                maker_bbo.spread_bps >= cfg.step_inside_spread_bps
                    || (is_exit && exit_urgency >= 0.50 && maker_bbo.spread_bps >= 1.8)
            };
        let max_passive = if allow_step {
            let candidate = if is_exit || lag_front_step {
                spec.round_price(maker_bbo.ask_px - tick, false)
            } else {
                spec.round_price(maker_bbo.bid_px + tick, false)
            };
            if candidate < maker_bbo.ask_px - 1e-12 && candidate > maker_bbo.bid_px + 1e-12 {
                candidate
            } else {
                spec.round_price(maker_bbo.bid_px, false)
            }
        } else {
            spec.round_price(maker_bbo.bid_px, false)
        };
        let target = raw_px.min(max_passive);
        let rounded = spec.round_price(target, false);
        if rounded > 0.0 && rounded < maker_bbo.ask_px - 1e-12 {
            Some(rounded)
        } else {
            None
        }
    };

    let calc_ask_px = |raw_px: f64, is_exit: bool| -> Option<f64> {
        let allow_step = tick > 0.0
            && if cfg.spike_catcher {
                (is_exit || lag_front_step) && maker_bbo.spread_bps >= cfg.step_inside_spread_bps
            } else if grid_mode {
                is_exit && maker_bbo.spread_bps >= cfg.step_inside_spread_bps
            } else {
                maker_bbo.spread_bps >= cfg.step_inside_spread_bps
                    || (is_exit && exit_urgency >= 0.50 && maker_bbo.spread_bps >= 1.8)
            };
        let min_passive = if allow_step {
            let candidate = if is_exit || lag_front_step {
                spec.round_price(maker_bbo.bid_px + tick, true)
            } else {
                spec.round_price(maker_bbo.ask_px - tick, true)
            };
            if candidate > maker_bbo.bid_px + 1e-12 && candidate < maker_bbo.ask_px - 1e-12 {
                candidate
            } else {
                spec.round_price(maker_bbo.ask_px, true)
            }
        } else {
            spec.round_price(maker_bbo.ask_px, true)
        };
        let target = raw_px.max(min_passive);
        let rounded = spec.round_price(target, true);
        if rounded > maker_bbo.bid_px + 1e-12 {
            Some(rounded)
        } else {
            None
        }
    };

    let entry_half_bps = if cfg.spike_catcher {
        (cfg.spike_entry_offset_bps + cfg.vol_mult * vol_bps + adv_penalty_bps)
            .max(cfg.min_half_spread_bps)
    } else {
        (spec.maker_fee_bps + cfg.edge_bps + cfg.vol_mult * vol_bps + adv_penalty_bps)
            .max(cfg.min_half_spread_bps)
    };

    let bid = if want_bid {
        let is_exit = is_short;
        let raw_px = if is_exit {
            if cfg.spike_catcher {
                // Monotonically tighten passive exit as `exit_urgency: 0 -> 1` even when
                // `exit_target_edge_bps < 0`! (Fixes v2.2 bug where negative * (1 - urgency) moved toward 0.)
                let extra = cfg.exit_urgency_extra_bps.max(0.0);
                let urgent_floor = (cfg.exit_target_edge_bps - extra).min(-extra);
                let exit_off = cfg.exit_target_edge_bps
                    + exit_urgency * (urgent_floor - cfg.exit_target_edge_bps);
                let fair_exit = fair_px * (1.0 - exit_off * 1e-4);
                // When self-anchored EMA lags a fast sweep (`leader_bbo_opt.is_none()`), step to #1
                // front-of-queue once live BBO covers round-trip Maker fees + margin.
                // On external-leader tracks (`alt-spike`), trust live Binance fair_exit so we capture
                // the full +15..+35bp HL catch-up instead of dumping early at +4bp!
                let allow_foq_tp = pos.avg_entry_px > 0.0
                    && spike_armed_mode
                    && (leader_bbo_opt.is_none()
                        || (cfg.spike_tp_foq_after_sec > 0.0 && hold_sec >= cfg.spike_tp_foq_after_sec));
                let tp_bid = if allow_foq_tp {
                    let min_edge_bps = if leader_bbo_opt.is_none() {
                        (2.0 * spec.maker_fee_bps + 1.0) * (1.0 - 0.85 * exit_urgency)
                    } else {
                        (2.0 * spec.maker_fee_bps + 2.5) * (1.0 - 0.60 * exit_urgency)
                    };
                    let foq_bid = if tick > 0.0 && maker_bbo.bid_px + tick < maker_bbo.ask_px - 1e-12 {
                        spec.round_price(maker_bbo.bid_px + tick, false)
                    } else {
                        maker_bbo.bid_px
                    };
                    (pos.avg_entry_px * (1.0 - min_edge_bps * 1e-4)).min(foq_bid)
                } else {
                    0.0
                };
                fair_exit.max(tp_bid)
            } else {
                // Fair-anchored passive unwind (tightens smoothly toward reservation/fair without panic dump!)
                let half = (entry_half_bps * (1.0 - 0.75 * exit_urgency)).max(0.25);
                reservation_px * (1.0 - half * 1e-4)
            }
        } else {
            let half = entry_half_bps + q.max(0.0) * cfg.inv_skew_bps * 0.5;
            if cfg.spike_catcher {
                let fair_bid = fair_px * (1.0 - half * 1e-4);
                if spike_armed_mode {
                    if lag_front_step {
                        // Binance-lead / HL-lag capture (`0x7ec66f20`): price up to `fair - half`,
                        // clamped strictly PostOnly (`<= ask_px - tick`) to grab front-of-queue on lagging HL!
                        fair_bid
                    } else {
                        // Self-anchored or non-lag dump-fade: join dumped BBO (strictly <= fair - half)
                        fair_bid.min(maker_bbo.bid_px)
                    }
                } else {
                    // Legacy 24/7 outer net: strictly behind BOTH Fair Value AND current BBO bid
                    let book_bid = maker_bbo.bid_px * (1.0 - (cfg.spike_entry_offset_bps * 0.5) * 1e-4);
                    fair_bid.min(book_bid)
                }
            } else {
                reservation_px * (1.0 - half * 1e-4)
            }
        };
        calc_bid_px(raw_px, is_exit).and_then(|px| {
            let target_qty = if is_exit {
                spec.floor_qty(pos.qty.abs().min((cfg.clip_notional_usd * 2.5) / px))
            } else {
                spec.floor_qty(cfg.clip_notional_usd / px)
            };
            // Hyperliquid exempts `reduce_only` orders from the $10 min_notional minimum;
            // enforcing min_notional on exits caused $5-$10 positions (e.g. ANTH $5.5) to deadlock!
            if target_qty >= spec.min_base && (is_exit || target_qty * px >= spec.min_notional) {
                Some(QuoteSideTarget {
                    price: px,
                    qty: target_qty,
                    reduce_only: is_exit,
                })
            } else {
                None
            }
        })
    } else {
        None
    };

    let ask = if want_ask {
        let is_exit = is_long;
        let raw_px = if is_exit {
            if cfg.spike_catcher {
                let extra = cfg.exit_urgency_extra_bps.max(0.0);
                let urgent_floor = (cfg.exit_target_edge_bps - extra).min(-extra);
                let exit_off = cfg.exit_target_edge_bps
                    + exit_urgency * (urgent_floor - cfg.exit_target_edge_bps);
                let fair_exit = fair_px * (1.0 + exit_off * 1e-4);
                let allow_foq_tp = pos.avg_entry_px > 0.0
                    && spike_armed_mode
                    && (leader_bbo_opt.is_none()
                        || (cfg.spike_tp_foq_after_sec > 0.0 && hold_sec >= cfg.spike_tp_foq_after_sec));
                let tp_ask = if allow_foq_tp {
                    let min_edge_bps = if leader_bbo_opt.is_none() {
                        (2.0 * spec.maker_fee_bps + 1.0) * (1.0 - 0.85 * exit_urgency)
                    } else {
                        (2.0 * spec.maker_fee_bps + 2.5) * (1.0 - 0.60 * exit_urgency)
                    };
                    let foq_ask = if tick > 0.0 && maker_bbo.ask_px - tick > maker_bbo.bid_px + 1e-12 {
                        spec.round_price(maker_bbo.ask_px - tick, true)
                    } else {
                        maker_bbo.ask_px
                    };
                    (pos.avg_entry_px * (1.0 + min_edge_bps * 1e-4)).max(foq_ask)
                } else {
                    f64::INFINITY
                };
                fair_exit.min(tp_ask)
            } else {
                let half = (entry_half_bps * (1.0 - 0.75 * exit_urgency)).max(0.25);
                reservation_px * (1.0 + half * 1e-4)
            }
        } else {
            let half = entry_half_bps + (-q).max(0.0) * cfg.inv_skew_bps * 0.5;
            if cfg.spike_catcher {
                let fair_ask = fair_px * (1.0 + half * 1e-4);
                if spike_armed_mode {
                    if lag_front_step {
                        fair_ask
                    } else {
                        // Self-anchored or non-lag pump-fade: join spiked BBO (strictly >= fair + half)
                        fair_ask.max(maker_bbo.ask_px)
                    }
                } else {
                    let book_ask = maker_bbo.ask_px * (1.0 + (cfg.spike_entry_offset_bps * 0.5) * 1e-4);
                    fair_ask.max(book_ask)
                }
            } else {
                reservation_px * (1.0 + half * 1e-4)
            }
        };
        calc_ask_px(raw_px, is_exit).and_then(|px| {
            let target_qty = if is_exit {
                spec.floor_qty(pos.qty.abs().min((cfg.clip_notional_usd * 2.5) / px))
            } else {
                spec.floor_qty(cfg.clip_notional_usd / px)
            };
            // Hyperliquid exempts `reduce_only` orders from the $10 min_notional minimum;
            // enforcing min_notional on exits caused $5-$10 positions (e.g. ANTH $5.5) to deadlock!
            if target_qty >= spec.min_base && (is_exit || target_qty * px >= spec.min_notional) {
                Some(QuoteSideTarget {
                    price: px,
                    qty: target_qty,
                    reduce_only: is_exit,
                })
            } else {
                None
            }
        })
    } else {
        None
    };

    let (bid, ask, extra_bids, extra_asks) = if grid_mode {
        // Multi-level wide-spread passive grid (`0x215df04b` io:PRL style):
        // - Reducing side: L0 sits aggressively at front-of-queue / reservation_px to harvest wide spread.
        // - Opening/adding side: geometric ladder from `base_start_bps` outward to catch thin-book sweeps.
        let levels = cfg.grid_levels.min(12);
        let base_start_bps = (cfg.grid_start_bps + spec.maker_fee_bps * 2.5 + cfg.vol_mult * vol_bps)
            .max(spec.maker_fee_bps * 2.0 + cfg.edge_bps)
            .max(cfg.min_half_spread_bps);
        let step_bps = cfg.grid_step_bps.max(5.0);
        let sym_budget = (cfg.max_sym_notional_usd - abs_pos_notional).max(0.0);
        let port_budget = (risk.max_total_gross_notional_usd - total_gross_notional_usd).max(0.0);
        let open_budget = sym_budget.min(port_budget);

        let build_grid_side = |side: Side, is_exit: bool, want: bool| -> (Option<QuoteSideTarget>, Vec<QuoteSideTarget>) {
            if !want {
                return (None, Vec::new());
            }
            if is_exit {
                let exit_half = ((spec.maker_fee_bps + cfg.edge_bps).max(1.5)
                    * (1.0 - 0.70 * exit_urgency))
                    .max(0.5);
                let tp_bps = (2.0 * spec.maker_fee_bps + cfg.edge_bps * (1.0 - 0.65 * exit_urgency))
                    .max(spec.maker_fee_bps + 0.5);
                let raw_px = match side {
                    Side::Buy => {
                        let fair_exit = reservation_px * (1.0 - exit_half * 1e-4);
                        let live_floor = if pos.avg_entry_px > 0.0 {
                            (pos.avg_entry_px * (1.0 - tp_bps * 1e-4)).min(maker_bbo.bid_px)
                        } else {
                            maker_bbo.bid_px
                        };
                        fair_exit.max(live_floor)
                    }
                    Side::Sell => {
                        let fair_exit = reservation_px * (1.0 + exit_half * 1e-4);
                        let live_cap = if pos.avg_entry_px > 0.0 {
                            (pos.avg_entry_px * (1.0 + tp_bps * 1e-4)).max(maker_bbo.ask_px)
                        } else {
                            maker_bbo.ask_px
                        };
                        fair_exit.min(live_cap)
                    }
                };
                let px_opt = match side {
                    Side::Buy => calc_bid_px(raw_px, true),
                    Side::Sell => calc_ask_px(raw_px, true),
                };
                let l0 = px_opt.and_then(|px| {
                    let qty = spec.floor_qty(pos.qty.abs().min((cfg.clip_notional_usd * 3.0) / px));
                    if qty >= spec.min_base {
                        Some(QuoteSideTarget { price: px, qty, reduce_only: true })
                    } else {
                        None
                    }
                });
                return (l0, Vec::new());
            }
            let skew_shift = match side {
                Side::Buy => q.max(0.0) * cfg.inv_skew_bps,
                Side::Sell => (-q).max(0.0) * cfg.inv_skew_bps,
            };
            let mut out: Vec<QuoteSideTarget> = Vec::with_capacity(levels);
            let mut planned_ntl = 0.0f64;
            let mut last_px = 0.0f64;
            for i in 0..levels {
                let idx = i as f64;
                let lvl_ntl = cfg.clip_notional_usd * (1.0 + 0.15 * idx);
                if planned_ntl + lvl_ntl > open_budget + 1e-6 {
                    break;
                }
                let off_bps = base_start_bps + skew_shift + idx * step_bps * (1.0 + 0.20 * idx);
                // Anchor opening ladder to the conservative side of `(fair_px, maker_mid)` so a lagging
                // self-EMA after a sharp price step NEVER slams passive grid bids/asks directly onto BBO!
                let raw_px = match side {
                    Side::Buy => fair_px.min(maker_mid) * (1.0 - off_bps * 1e-4),
                    Side::Sell => fair_px.max(maker_mid) * (1.0 + off_bps * 1e-4),
                };
                let rounded = match side {
                    Side::Buy => {
                        let p = spec.round_price(raw_px.min(maker_bbo.bid_px), false);
                        if p > 0.0 && p < maker_bbo.ask_px - 1e-12 && (last_px == 0.0 || p < last_px - 1e-12) {
                            Some(p)
                        } else {
                            None
                        }
                    }
                    Side::Sell => {
                        let p = spec.round_price(raw_px.max(maker_bbo.ask_px), true);
                        if p > maker_bbo.bid_px + 1e-12 && (last_px == 0.0 || p > last_px + 1e-12) {
                            Some(p)
                        } else {
                            None
                        }
                    }
                };
                let Some(px) = rounded else { continue };
                let qty = spec.floor_qty(lvl_ntl / px);
                if qty >= spec.min_base && qty * px >= spec.min_notional {
                    planned_ntl += qty * px;
                    last_px = px;
                    out.push(QuoteSideTarget { price: px, qty, reduce_only: false });
                }
            }
            if out.is_empty() {
                (None, Vec::new())
            } else {
                let l0 = out.remove(0);
                (Some(l0), out)
            }
        };

        let (gb, geb) = build_grid_side(Side::Buy, is_short, want_bid);
        let (ga, gea) = build_grid_side(Side::Sell, is_long, want_ask);
        (gb, ga, geb, gea)
    } else {
        (bid, ask, Vec::new(), Vec::new())
    };

    let status_note = if daily_halted {
        "daily_loss_halt"
    } else if hard_stop_frozen && !has_pos {
        "hard_stop_freeze"
    } else if dislocated && !has_pos {
        "dislocation_halt"
    } else if bid_toxic && ask_toxic {
        "toxic_both"
    } else if bid_toxic {
        "toxic_pull_bid"
    } else if ask_toxic {
        "toxic_pull_ask"
    } else if has_pos {
        "unloading_inv"
    } else if bid_fill_cd || ask_fill_cd {
        "post_fill_cd"
    } else if !spread_ok_for_entry {
        "narrow_spread_skip"
    } else if quota_pause_entries {
        "quota_throttle"
    } else if spike_armed_mode && !bid_armed && !ask_armed {
        "spike_standby"
    } else if spike_armed_mode {
        "spike_armed"
    } else if cfg.spike_catcher {
        "spike_net"
    } else if grid_mode {
        "grid_quoting"
    } else {
        "quoting"
    };

    QuoteDecision {
        fair_px,
        basis_bps,
        leader_jump_bps: leader_jump,
        vol_bps,
        bid,
        ask,
        extra_bids,
        extra_asks,
        urgent_cancel_bid: bid_toxic && bid.is_none(),
        urgent_cancel_ask: ask_toxic && ask.is_none(),
        emergency_flatten: None,
        status_note,
    }
}

pub fn needs_requote(
    resting_px: f64,
    resting_qty: f64,
    target: &QuoteSideTarget,
    last_action_ms: i64,
    now_ms: i64,
    min_requote_ms: i64,
    deadband_bps: f64,
) -> bool {
    if now_ms - last_action_ms < min_requote_ms {
        return false;
    }
    if resting_px <= 0.0 {
        return true;
    }
    let px_diff_bps = ((target.price - resting_px).abs() / resting_px) * 1e4;
    let qty_diff_ratio = if resting_qty > 0.0 {
        (target.qty - resting_qty).abs() / resting_qty
    } else {
        1.0
    };
    px_diff_bps >= deadband_bps || qty_diff_ratio >= 0.25
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_core::VenueId;
    use std::collections::HashMap;

    fn sample_spec(venue: VenueId, sym: &str, fee_bps: f64) -> InstrumentSpec {
        InstrumentSpec {
            venue,
            symbol: sym.into(),
            venue_symbol: sym.into(),
            market_id: 200001,
            price_decimals: 4,
            size_decimals: 2,
            tick_size: 0.0,
            step_size: 0.01,
            min_base: 0.01,
            min_notional: 10.0,
            maker_fee_bps: fee_bps,
            taker_fee_bps: fee_bps * 3.0,
            max_leverage: 10.0,
            use_hl_sigfig: true,
            tick_tiers: vec![],
        }
    }

    fn sample_bbo(bid: f64, ask: f64) -> BboSnapshot {
        let mid = 0.5 * (bid + ask);
        BboSnapshot {
            bid_px: bid,
            bid_sz: 10.0,
            ask_px: ask,
            ask_sz: 10.0,
            mid,
            microprice: mid,
            spread_bps: ((ask - bid) / mid) * 1e4,
            ofi: 0.0,
            last_update_us: 1_000_000,
        }
    }

    fn io_cfg() -> TrackConfig {
        TrackConfig {
            enabled: true,
            spike_catcher: false,
            clip_notional_usd: 150.0,
            max_sym_notional_usd: 450.0,
            min_entry_spread_bps: 1.0,
            min_half_spread_bps: 0.90,
            spike_entry_offset_bps: 9.0,
            spike_arm_bps: 0.0,
            spike_arm_ttl_ms: 8_000,
            soft_time_stop_sec: 0.0,
            max_hold_sec: 0.0,
            exit_target_edge_bps: 0.40,
            exit_urgency_extra_bps: 1.0,
            exit_min_requote_ms: 400,
            exit_deadband_bps: 0.60,
            edge_bps: 0.55,
            vol_mult: 0.70,
            step_inside_spread_bps: 3.2,
            inv_skew_bps: 3.0,
            exit_tighten_start_sec: 20.0,
            exit_tighten_full_sec: 120.0,
            toxic_pull_bps: 0.90,
            toxic_cooldown_ms: 2200,
            post_fill_cooldown_ms: 2500,
            max_dislocation_bps: 25.0,
            min_requote_ms: 450,
            requote_deadband_bps: 0.65,
            hard_stop_loss_bps: 0.0,
            spike_tp_foq_after_sec: 0.0,
            leader_lag_capture: false,
            grid_levels: 1,
            grid_start_bps: 0.0,
            grid_step_bps: 0.0,
            basis_fast_halflife_sec: 25.0,
            basis_slow_halflife_sec: 240.0,
            symbols: vec!["NVDA".into()],
            leader_overrides: HashMap::new(),
        }
    }

    fn spike_cfg() -> TrackConfig {
        TrackConfig {
            enabled: true,
            spike_catcher: true,
            clip_notional_usd: 150.0,
            max_sym_notional_usd: 450.0,
            min_entry_spread_bps: 0.0,
            min_half_spread_bps: 2.0,
            spike_entry_offset_bps: 10.0,
            spike_arm_bps: 0.0,
            spike_arm_ttl_ms: 8_000,
            soft_time_stop_sec: 0.0,
            max_hold_sec: 0.0,
            exit_target_edge_bps: 0.40,
            exit_urgency_extra_bps: 1.0,
            exit_min_requote_ms: 400,
            exit_deadband_bps: 0.60,
            edge_bps: 0.50,
            vol_mult: 1.0,
            step_inside_spread_bps: 2.5,
            inv_skew_bps: 4.0,
            exit_tighten_start_sec: 10.0,
            exit_tighten_full_sec: 60.0,
            toxic_pull_bps: 2.2,
            toxic_cooldown_ms: 2000,
            post_fill_cooldown_ms: 4000,
            max_dislocation_bps: 0.0,
            min_requote_ms: 1200,
            requote_deadband_bps: 3.0,
            hard_stop_loss_bps: 0.0,
            spike_tp_foq_after_sec: 0.0,
            leader_lag_capture: false,
            grid_levels: 1,
            grid_start_bps: 0.0,
            grid_step_bps: 0.0,
            basis_fast_halflife_sec: 25.0,
            basis_slow_halflife_sec: 240.0,
            symbols: vec!["MON".into()],
            leader_overrides: HashMap::new(),
        }
    }

    fn v2_risk() -> RiskConfig {
        RiskConfig {
            max_daily_loss_usd: 45.0,
            max_total_gross_notional_usd: 3500.0,
            max_book_stale_ms: 6000,
            hard_stop_loss_bps: 75.0,
            hard_stop_cooldown_sec: 600,
            max_hold_sec: 0.0, // Pure Maker: disabled!
            allow_emergency_ioc: true,
        }
    }

    #[test]
    fn test_ratio_normalized_fair_for_io_anth_vs_xyz_ant() {
        let cfg = io_cfg();
        let mut sig = SymbolSignalState::default();
        // io:ANTH = $2786.0, xyz:ANT = $158.0 (ratio ~ 17.6329)
        sig.update_ratio(2786.0, 158.0, 1000, &cfg);
        // xyz:ANT jumps +0.5% -> 158.79 -> implied io:ANTH fair MUST be ~ 2786 * 1.005 = 2799.93!
        let fair = 158.79 * sig.effective_ratio();
        assert!((fair - 2799.93).abs() < 0.05, "expected ~2799.93, got {}", fair);
    }

    #[test]
    fn test_spike_catcher_quotes_outer_net_and_exits_fast_at_fair() {
        let spec = sample_spec(VenueId::HlMain, "MON", 1.50);
        let cfg = spike_cfg();
        let risk = v2_risk();
        let maker = sample_bbo(100.00, 100.01); // tight 1bp spread (still quotes outer net!)
        let leader = sample_bbo(100.00, 100.01);
        let mut sig = SymbolSignalState::default();
        sig.update_ratio(maker.mid, leader.microprice, 1000, &cfg);

        // 1. Flat: quotes outer spike net ~10bp away from fair!
        let d_open = compute_quote(
            2000, &maker, Some(&leader), &spec, &sig, PositionView::default(),
            0.0, false, false, &cfg, &risk,
        );
        let b = d_open.bid.expect("must quote outer bid");
        let a = d_open.ask.expect("must quote outer ask");
        assert!(b.price <= 99.92, "outer bid {} should be >=8bp below mid 100.005", b.price);
        assert!(a.price >= 100.09, "outer ask {} should be >=8bp above mid 100.005", a.price);
        assert_eq!(d_open.status_note, "spike_net");

        // 2. Caught a +15bp sweep short @ 100.15 -> immediately quotes passive reducing Bid right at BBO (~100.00)!
        let pos = PositionView { qty: -1.5, avg_entry_px: 100.15, open_ts_ms: 2500 };
        let d_exit = compute_quote(
            3000, &maker, Some(&leader), &spec, &sig, pos,
            150.0, false, false, &cfg, &risk,
        );
        let exit_b = d_exit.bid.expect("must immediately quote reducing bid near fair");
        assert!(exit_b.reduce_only);
        assert!(exit_b.price >= 99.99 && exit_b.price < maker.ask_px, "exit bid {} should sit right near fair", exit_b.price);
    }

    #[test]
    fn test_self_anchored_ema_resists_thin_book_sweep() {
        let cfg = spike_cfg();
        let mut sig = SymbolSignalState::default();
        sig.on_self_mid_tick(100.0, 1000, &cfg);
        sig.on_self_mid_tick(100.0, 2000, &cfg);
        // Sudden +25bp retail sweep to 100.25 -> robust clamped EMA stays very close to 100.00!
        sig.on_self_mid_tick(100.25, 2100, &cfg);
        assert!(sig.self_fair_px() < 100.01, "self fair {} must resist single-tick sweep", sig.self_fair_px());
    }

    #[test]
    fn test_zero_max_hold_disables_taker_timeout_flatten() {
        let spec = sample_spec(VenueId::EntropyIo, "NVDA", 0.30);
        let cfg = io_cfg();
        let risk = v2_risk(); // max_hold_sec = 0.0
        let maker = sample_bbo(100.00, 100.03);
        let leader = sample_bbo(100.00, 100.03);
        let sig = SymbolSignalState::default();
        // Held 500 seconds (slightly -5bp) -> MUST stay pure Maker, ZERO emergency flatten!
        let pos = PositionView { qty: 1.5, avg_entry_px: 100.05, open_ts_ms: 1000 };
        let dec = compute_quote(
            501_000, &maker, Some(&leader), &spec, &sig, pos,
            150.0, false, false, &cfg, &risk,
        );
        assert!(dec.emergency_flatten.is_none(), "max_hold_sec=0 must NEVER Taker-flatten!");
        assert!(dec.ask.expect("must still quote passive Ask").reduce_only);
    }

    #[test]
    fn test_post_fill_same_side_cooldown_blocks_instant_flip() {
        let spec = sample_spec(VenueId::EntropyIo, "NVDA", 0.30);
        let cfg = io_cfg();
        let risk = v2_risk();
        let maker = sample_bbo(100.00, 100.03);
        let leader = sample_bbo(100.00, 100.03);
        let mut sig = SymbolSignalState::default();
        // Just filled SELL at t=2000 -> Ask must be suppressed for 2500ms, Bid still allowed!
        sig.record_fill_cooldown(Side::Sell, 2000, cfg.post_fill_cooldown_ms);
        let dec = compute_quote(
            2500, &maker, Some(&leader), &spec, &sig, PositionView::default(),
            0.0, false, false, &cfg, &risk,
        );
        assert!(dec.ask.is_none(), "Ask must stay on post-fill cooldown");
        assert!(dec.bid.is_some(), "Opposite side Bid stays active");
    }

    #[test]
    fn test_dislocation_and_hard_stop_freeze_block_freight_train() {
        let spec = sample_spec(VenueId::EntropyIo, "ANDURIL", 0.30);
        let cfg = io_cfg();
        let risk = v2_risk();
        let mut sig = SymbolSignalState::default();
        sig.update_ratio(190.0, 190.0, 1000, &cfg);
        // Decoupled +400bp pump on Maker (198.0) while Leader stuck at 190.0 -> MUST halt opening!
        let maker = sample_bbo(197.90, 198.10);
        let leader = sample_bbo(189.95, 190.05);
        let dec = compute_quote(
            2000, &maker, Some(&leader), &spec, &sig, PositionView::default(),
            0.0, false, false, &cfg, &risk,
        );
        assert!(dec.bid.is_none() && dec.ask.is_none(), "must halt entries on >25bp dislocation");
        assert_eq!(dec.status_note, "dislocation_halt");

        // After hard-stop freeze -> opening blocked for 10 min even when prices align!
        sig.record_hard_stop(2000, risk.hard_stop_cooldown_sec);
        let aligned_maker = sample_bbo(189.95, 190.05);
        let dec2 = compute_quote(
            5000, &aligned_maker, Some(&leader), &spec, &sig, PositionView::default(),
            0.0, false, false, &cfg, &risk,
        );
        assert!(dec2.bid.is_none() && dec2.ask.is_none());
        assert_eq!(dec2.status_note, "hard_stop_freeze");
    }

    #[test]
    fn test_negative_exit_offset_tightens_monotonically_never_becomes_conservative() {
        let spec = sample_spec(VenueId::HlMain, "MON", 1.50);
        let mut cfg = spike_cfg();
        cfg.exit_target_edge_bps = -0.50;
        cfg.exit_urgency_extra_bps = 1.0;
        cfg.step_inside_spread_bps = 0.60;
        let risk = v2_risk();
        // Wide enough spread (40bp: 99.80 / 100.20, mid 100.00) so raw exit price isn't clamped at BBO
        let maker = sample_bbo(99.80, 100.20);
        let leader = sample_bbo(99.99, 100.01);
        let mut sig = SymbolSignalState::default();
        sig.update_ratio(maker.mid, leader.microprice, 1000, &cfg);

        // Long position opened at t=2000: Ask MUST monotonically drop (more aggressive) from t=5s -> 35s -> 65s!
        let pos_long = PositionView { qty: 1.5, avg_entry_px: 99.85, open_ts_ms: 2_000 };
        let a_early = compute_quote(7_000, &maker, Some(&leader), &spec, &sig, pos_long, 150.0, false, false, &cfg, &risk)
            .ask.expect("early ask").price;
        let a_mid = compute_quote(37_000, &maker, Some(&leader), &spec, &sig, pos_long, 150.0, false, false, &cfg, &risk)
            .ask.expect("mid ask").price;
        let a_late = compute_quote(67_000, &maker, Some(&leader), &spec, &sig, pos_long, 150.0, false, false, &cfg, &risk)
            .ask.expect("late ask").price;
        assert!(a_early >= a_mid && a_mid >= a_late && a_late < a_early,
            "Long exit ask must drop monotonically with hold time: early={} mid={} late={}", a_early, a_mid, a_late);
        assert!(a_late > maker.bid_px, "must stay strictly PostOnly > bid");

        // Short position opened at t=2000: Bid MUST monotonically rise (more aggressive) from t=5s -> 35s -> 65s!
        let pos_short = PositionView { qty: -1.5, avg_entry_px: 100.15, open_ts_ms: 2_000 };
        let b_early = compute_quote(7_000, &maker, Some(&leader), &spec, &sig, pos_short, 150.0, false, false, &cfg, &risk)
            .bid.expect("early bid").price;
        let b_mid = compute_quote(37_000, &maker, Some(&leader), &spec, &sig, pos_short, 150.0, false, false, &cfg, &risk)
            .bid.expect("mid bid").price;
        let b_late = compute_quote(67_000, &maker, Some(&leader), &spec, &sig, pos_short, 150.0, false, false, &cfg, &risk)
            .bid.expect("late bid").price;
        assert!(b_early <= b_mid && b_mid <= b_late && b_late > b_early,
            "Short exit bid must rise monotonically with hold time: early={} mid={} late={}", b_early, b_mid, b_late);
        assert!(b_late < maker.ask_px, "must stay strictly PostOnly < ask");
    }

    #[test]
    fn test_event_driven_spike_arming_and_15s_30s_time_stops() {
        let spec = sample_spec(VenueId::HlXyz, "USAR", 0.30);
        let mut cfg = spike_cfg();
        cfg.spike_arm_bps = 14.0;
        cfg.spike_arm_ttl_ms = 8_000;
        cfg.spike_entry_offset_bps = 8.0;
        cfg.soft_time_stop_sec = 15.0;
        cfg.max_hold_sec = 30.0;
        let risk = v2_risk(); // risk.max_hold_sec = 0.0 (track overrides!)

        let mut sig = SymbolSignalState::default();
        // 1. Warmup 3s at 100.00 -> MUST stay completely flat/standby (0 resting orders!)
        for t in [1_000, 2_000, 3_000, 4_000] {
            let pf = sig.self_fair_px();
            sig.on_maker_tick(100.0, pf, t, false, &cfg);
            sig.on_self_mid_tick(100.0, t, &cfg);
        }
        let quiet = sample_bbo(99.99, 100.01);
        let d_quiet = compute_quote(4_000, &quiet, None, &spec, &sig, PositionView::default(), 0.0, false, false, &cfg, &risk);
        assert!(d_quiet.bid.is_none() && d_quiet.ask.is_none());
        assert_eq!(d_quiet.status_note, "spike_standby");

        // 2. Sudden +18bp pump to 100.18 in 500ms -> arms ASK ONLY to fade the pump!
        let pf = sig.self_fair_px();
        sig.on_maker_tick(100.18, pf, 4_500, false, &cfg);
        sig.on_self_mid_tick(100.18, 4_500, &cfg);
        let spiked = sample_bbo(100.16, 100.20);
        let d_armed = compute_quote(4_500, &spiked, None, &spec, &sig, PositionView::default(), 0.0, false, false, &cfg, &risk);
        assert!(d_armed.bid.is_none(), "pump spike must NOT arm Bid");
        let ask = d_armed.ask.expect("pump spike must arm Ask fade");
        assert!(!ask.reduce_only && ask.price >= 100.18, "armed ask {} should join spiked BBO", ask.price);
        assert_eq!(d_armed.status_note, "spike_armed");

        // 3. Tier-1 soft time-stop at 15s: green short (+12bp >= 0.90bp taker fee) locks profit via Taker!
        let short_pos = PositionView { qty: -1.5, avg_entry_px: 100.20, open_ts_ms: 4_500 };
        let reverted = sample_bbo(100.05, 100.08);
        let d_15s_green = compute_quote(20_000, &reverted, None, &spec, &sig, short_pos, 150.0, false, false, &cfg, &risk);
        assert_eq!(d_15s_green.status_note, "soft_time_lock");
        assert!(d_15s_green.emergency_flatten.is_some());

        // 3b. Barely-green short (+1.0bp < 0.30bp maker + 0.90bp taker = 1.20bp) MUST NOT lock a net-fee loss!
        let tiny_green = sample_bbo(100.18, 100.19);
        let d_15s_tiny = compute_quote(20_000, &tiny_green, None, &spec, &sig, short_pos, 150.0, false, false, &cfg, &risk);
        assert!(d_15s_tiny.emergency_flatten.is_none(), "soft_time_lock must cover both maker+taker fees");

        // 4. Underwater short at 15s (-10bp) does NOT trigger soft lock -> waits for passive reversion up to 30s!
        let adverse = sample_bbo(100.28, 100.30);
        let d_15s_red = compute_quote(20_000, &adverse, None, &spec, &sig, short_pos, 150.0, false, false, &cfg, &risk);
        assert!(d_15s_red.emergency_flatten.is_none());
        assert!(d_15s_red.bid.expect("must keep passive exit bid").reduce_only);

        // 5. At 30s, unconditional hard time-stop flattens!
        let d_30s = compute_quote(35_000, &adverse, None, &spec, &sig, short_pos, 150.0, false, false, &cfg, &risk);
        assert_eq!(d_30s.status_note, "max_hold_flatten");
        assert!(d_30s.emergency_flatten.is_some());

        // 6. External-leader (`alt-spike`) persistent slow basis drift (+15bp steady, 0bp 3s jump) MUST NOT arm!
        let mut alt_cfg = cfg.clone();
        alt_cfg.spike_arm_bps = 12.0;
        let mut alt_sig = SymbolSignalState::default();
        alt_sig.update_ratio(100.0, 100.0, 1_000, &alt_cfg);
        for t in [1_000, 2_000, 3_000, 4_000, 7_000, 10_000] {
            alt_sig.on_maker_tick(100.15, 100.0, t, true, &alt_cfg);
        }
        assert!(10_000 >= alt_sig.armed_ask_until_ms, "persistent basis drift with 0bp 3s jump must NOT arm");
    }

    #[test]
    fn test_sub_min_notional_reduce_only_exits_and_spike_foq_maker_profit_take() {
        // 1. $5.50 ANTH position (in [$5, $10) dead zone) MUST emit a reduce_only Ask instead of deadlocking!
        let mut anth_spec = sample_spec(VenueId::EntropyIo, "ANTH", 0.30);
        anth_spec.size_decimals = 3;
        anth_spec.step_size = 0.001;
        anth_spec.min_base = 0.001;
        let io = io_cfg();
        let risk = v2_risk();
        let bbo = sample_bbo(2750.0, 2751.0);
        let pos = PositionView { qty: 0.002, avg_entry_px: 2758.0, open_ts_ms: 1_000 }; // $5.50 underwater -29bp
        let dec = compute_quote(5_000, &bbo, Some(&bbo), &anth_spec, &SymbolSignalState::default(), pos, 5.5, false, false, &io, &risk);
        let exit_ask = dec.ask.expect("$5.50 reduce_only exit must NEVER be blocked by $10 min_notional!");
        assert!(exit_ask.reduce_only);
        assert!((exit_ask.qty - 0.002).abs() < 1e-9);

        // 2. Armed spike Short @ 48.18 when slow fair=48.10 and live BBO reverts partway to 48.155/48.165:
        //    passive exit Bid MUST step to #1 front-of-queue (~48.156) instead of sitting 11bp behind BBO at 48.10!
        let crcl_spec = sample_spec(VenueId::HlXyz, "CRCL", 0.30);
        let mut xyz = spike_cfg();
        xyz.spike_arm_bps = 14.0;
        xyz.step_inside_spread_bps = 0.50;
        xyz.exit_target_edge_bps = -0.30;
        xyz.exit_tighten_start_sec = 3.0;
        xyz.exit_tighten_full_sec = 14.0;
        let mut sig = SymbolSignalState::default();
        sig.self_ema_init = true;
        sig.self_ema_fast = 48.10;
        sig.self_ema_slow = 48.10;
        let reverted_bbo = sample_bbo(48.155, 48.165);
        let short_pos = PositionView { qty: -3.0, avg_entry_px: 48.180, open_ts_ms: 1_000 };
        let dec2 = compute_quote(5_000, &reverted_bbo, None, &crcl_spec, &sig, short_pos, 144.0, false, false, &xyz, &risk);
        let exit_bid = dec2.bid.expect("spike exit bid must exist");
        assert!(exit_bid.reduce_only);
        assert!(
            exit_bid.price > reverted_bbo.bid_px && exit_bid.price < reverted_bbo.ask_px,
            "spike exit bid {} should step to #1 front-of-queue inside {}/{} instead of lagging at 48.10",
            exit_bid.price, reverted_bbo.bid_px, reverted_bbo.ask_px
        );
    }

    #[test]
    fn test_binance_lead_hl_lag_arms_clears_toxic_and_steps_foq() {
        // Reproduces exact live STRK sequence captured from 0x7ec66f20:
        // 1) Binance dumps sharply -> sets bid_toxic for 2500ms.
        // 2) 1.5s later Binance V-bounces +25bp while HL Main lags -23bp cheap!
        //    leader_lag_capture MUST clear stale bid_toxic, arm Bid, and step to #1 front-of-queue PostOnly!
        let spec = sample_spec(VenueId::HlMain, "STRK", 1.50);
        let mut cfg = spike_cfg();
        cfg.spike_arm_bps = 10.0;
        cfg.spike_entry_offset_bps = 5.0;
        cfg.step_inside_spread_bps = 0.50;
        cfg.toxic_pull_bps = 5.0;
        cfg.toxic_cooldown_ms = 2500;
        cfg.leader_lag_capture = true;
        let risk = v2_risk();

        let mut sig = SymbolSignalState::default();
        // Warmup >= 2s at 100.00
        sig.on_maker_tick(100.00, 100.00, 1_000, true, &cfg);
        sig.update_ratio(100.00, 100.00, 1_000, &cfg);
        sig.on_leader_tick(100.00, 1_000, &cfg);
        sig.on_maker_tick(100.00, 100.00, 3_500, true, &cfg);
        sig.on_leader_tick(100.00, 3_500, &cfg);

        // Binance dumps -30bp at t=4000 -> sets bid_toxic until 6500
        sig.on_leader_tick(99.70, 4_000, &cfg);
        assert!(sig.bid_toxic_until_ms >= 6_500);
        sig.on_maker_tick(99.70, 99.70, 4_500, true, &cfg);

        // Binance V-bounces +25bp to 99.95 at t=5000 while HL still lags at 99.70/99.74 (spread=4bp, disloc=-23bp)
        let hl_lag = sample_bbo(99.70, 99.74);
        let bn_bounce = sample_bbo(99.94, 99.96);
        let jump = sig.on_leader_tick(bn_bounce.microprice, 5_000, &cfg);
        sig.on_leader_lag_check(hl_lag.mid, bn_bounce.microprice, jump, 5_000, &cfg);
        assert_eq!(sig.bid_toxic_until_ms, 0, "upward leader reversal must clear stale bid_toxic!");
        assert!(sig.armed_bid_until_ms > 5_000, "Binance-lead HL-lag must immediately arm Bid!");

        let dec = compute_quote(
            5_000, &hl_lag, Some(&bn_bounce), &spec, &sig, PositionView::default(),
            0.0, false, false, &cfg, &risk,
        );
        let bid = dec.bid.expect("armed lag Bid must be emitted");
        assert!(
            bid.price > hl_lag.bid_px && bid.price < hl_lag.ask_px,
            "lag Bid {} should step to #1 front-of-queue inside {}/{} while staying strictly PostOnly",
            bid.price, hl_lag.bid_px, hl_lag.ask_px
        );
        assert!(dec.ask.is_none(), "Ask must stay pulled while Binance is surging!");
    }

    #[test]
    fn test_wide_spread_multi_level_grid_quotes_ladder_and_bbo_exit() {
        // Reproduces 0x215df04b's io:PRL ladder: 6 levels per side when flat,
        // and aggressive #1 front-of-queue reduce_only L0 exit when holding inventory!
        let spec = sample_spec(VenueId::EntropyIo, "PRL", 3.00);
        let mut cfg = io_cfg();
        cfg.grid_levels = 6;
        cfg.grid_start_bps = 16.0;
        cfg.grid_step_bps = 18.0;
        cfg.clip_notional_usd = 50.0;
        cfg.max_sym_notional_usd = 450.0;
        cfg.inv_skew_bps = 20.0;
        cfg.step_inside_spread_bps = 1.0;
        cfg.min_entry_spread_bps = 0.0;
        let risk = v2_risk();

        let mut sig = SymbolSignalState::default();
        sig.on_self_mid_tick(100.0, 1_000, &cfg);
        sig.on_self_mid_tick(100.0, 2_000, &cfg);
        let bbo = sample_bbo(99.88, 100.12); // 24bp wide pre-IPO spread

        // 1. Flat -> 6 monotonic bid levels & 6 monotonic ask levels
        let d_flat = compute_quote(
            3_000, &bbo, None, &spec, &sig, PositionView::default(),
            0.0, false, false, &cfg, &risk,
        );
        assert_eq!(d_flat.status_note, "grid_quoting");
        let b0 = d_flat.bid.expect("grid L0 bid");
        let a0 = d_flat.ask.expect("grid L0 ask");
        assert_eq!(d_flat.extra_bids.len(), 5, "expected 5 extra bid levels (6 total)");
        assert_eq!(d_flat.extra_asks.len(), 5, "expected 5 extra ask levels (6 total)");
        assert!(b0.price <= bbo.bid_px && d_flat.extra_bids[0].price < b0.price);
        assert!(a0.price >= bbo.ask_px && d_flat.extra_asks[0].price > a0.price);

        // 2. Caught a sweep Short @ 100.60 -> L0 Bid steps inside wide spread to take profit as Maker!
        let short_pos = PositionView { qty: -1.5, avg_entry_px: 100.60, open_ts_ms: 4_000 };
        let d_short = compute_quote(
            5_000, &bbo, None, &spec, &sig, short_pos,
            150.0, false, false, &cfg, &risk,
        );
        let exit_b = d_short.bid.expect("reducing L0 bid must exist");
        assert!(exit_b.reduce_only);
        assert!(d_short.extra_bids.is_empty(), "reducing side should keep clean L0 exit");
        assert!(
            exit_b.price > bbo.bid_px && exit_b.price < bbo.ask_px,
            "grid reducing exit {} should step inside 24bp spread {}/{} to #1 front-of-queue",
            exit_b.price, bbo.bid_px, bbo.ask_px
        );
        assert!(!d_short.extra_asks.is_empty(), "adding side keeps skewed outer ladder");
    }

    #[test]
    fn test_external_leader_spike_tp_foq_after_sec() {
        let spec = sample_spec(VenueId::HlMain, "PUMP", 1.50);
        let mut cfg = spike_cfg();
        cfg.spike_arm_bps = 12.0;
        cfg.step_inside_spread_bps = 0.50;
        cfg.exit_target_edge_bps = -2.0;
        cfg.exit_tighten_start_sec = 3.0;
        cfg.exit_tighten_full_sec = 14.0;
        cfg.spike_tp_foq_after_sec = 8.0;
        let risk = v2_risk();

        let mut sig = SymbolSignalState::default();
        sig.ratio_init = true;
        sig.log_ratio_fast = 0.0;
        sig.log_ratio_slow = 0.0;
        // Long from 100.00; HL BBO moved up to 100.12/100.14 (+12bp), while Binance fair sits higher at 100.25
        let hl_bbo = sample_bbo(100.12, 100.14);
        let bn_bbo = sample_bbo(100.24, 100.26);
        let long_pos = PositionView { qty: 1.5, avg_entry_px: 100.00, open_ts_ms: 1_000 };

        // At hold_sec = 4s (< 8s): must still target Binance fair_exit (~100.23), NOT dump at HL BBO
        let dec_early = compute_quote(5_000, &hl_bbo, Some(&bn_bbo), &spec, &sig, long_pos, 150.0, false, false, &cfg, &risk);
        let ask_early = dec_early.ask.expect("early exit ask");
        assert!(ask_early.price > 100.18, "before spike_tp_foq_after_sec, ask {} should wait near fair", ask_early.price);

        // At hold_sec = 9s (>= 8s): profitable BBO should step down to #1 front-of-queue Maker (< 100.14, > 100.12)
        let dec_late = compute_quote(10_000, &hl_bbo, Some(&bn_bbo), &spec, &sig, long_pos, 150.0, false, false, &cfg, &risk);
        let ask_late = dec_late.ask.expect("late exit ask");
        assert!(
            ask_late.price > hl_bbo.bid_px && ask_late.price < hl_bbo.ask_px,
            "after spike_tp_foq_after_sec, ask {} should step to #1 FOQ inside {}/{}",
            ask_late.price, hl_bbo.bid_px, hl_bbo.ask_px
        );
    }

    #[test]
    fn test_self_ema_tracks_persistent_regime_shift_and_grid_never_traps_exit() {
        let spec = sample_spec(VenueId::EntropyIo, "PRL", 2.88);
        let mut cfg = io_cfg();
        cfg.grid_levels = 5;
        cfg.grid_start_bps = 40.0;
        cfg.grid_step_bps = 24.0;
        cfg.clip_notional_usd = 50.0;
        cfg.max_sym_notional_usd = 350.0;
        cfg.basis_fast_halflife_sec = 45.0;
        cfg.basis_slow_halflife_sec = 300.0;
        cfg.max_dislocation_bps = 450.0;
        cfg.min_entry_spread_bps = 0.0;
        let risk = v2_risk();

        let mut sig = SymbolSignalState::default();
        sig.on_self_mid_tick(1.4000, 1_000, &cfg);

        // 1. Even if fair_px temporarily lags +290bp above live market ($1.345),
        //    io-grid entry bids MUST stay >=40bp below live mid (never slam into BBO)
        //    and exit ask MUST sit near entry TP / live ask (never stranded at $1.381)!
        let bbo_post_dump = sample_bbo(1.3430, 1.3455);
        let d_open = compute_quote(
            5_000, &bbo_post_dump, None, &spec, &sig, PositionView::default(),
            0.0, false, false, &cfg, &risk,
        );
        let b0 = d_open.bid.expect("grid bid");
        assert!(
            b0.price <= 1.3442 * (1.0 - 0.0040),
            "grid opening bid {} must stay >=40bp below live mid even when self_ema lags",
            b0.price
        );

        let long_pos = PositionView { qty: 200.0, avg_entry_px: 1.3455, open_ts_ms: 4_000 };
        let d_exit = compute_quote(
            10_000, &bbo_post_dump, None, &spec, &sig, long_pos,
            269.0, false, false, &cfg, &risk,
        );
        let a0 = d_exit.ask.expect("grid exit ask");
        assert!(a0.reduce_only);
        assert!(
            a0.price <= 1.3480,
            "grid exit ask {} must sit near entry TP / live ask, NOT stranded at stale fair 1.38+",
            a0.price
        );

        // 2. Sustained 4% drop held for 90s must release ±6bp clamp and converge within 0.5% of $1.344!
        for s in 1..=90 {
            sig.on_self_mid_tick(1.3442, 1_000 + s * 1_000, &cfg);
        }
        let fair_after = sig.self_fair_px();
        assert!(
            (fair_after - 1.3442).abs() / 1.3442 < 0.006,
            "persistent regime shift must converge self_fair_px near 1.3442 within 90s, got {}",
            fair_after
        );
    }
}
