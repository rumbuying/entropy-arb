use crate::types::{
    GridConfig, GridDirection, OverlayMode, OverlayPhase, OverlayRuntimeState, RegimeMetrics,
};

/// Input snapshot for a single deterministic Scheme 1 overlay evaluation step
/// (shared verbatim between historical backtester and live shadow/live runtime engine!).
#[derive(Debug, Clone)]
pub struct OverlayEvalInput<'a> {
    pub cfg: &'a GridConfig,
    /// Planned maximum notional of the grid (M_max = qty_per_grid * N * avg_px; 0.65x for Neutral)
    pub max_grid_notional_usd: f64,
    /// Current signed grid position qty (>0 long, <0 short)
    pub grid_pos_qty: f64,
    /// Cumulative realized grid PnL (USD) used to boost profit-funded breakout sizing
    pub grid_realized_pnl_usd: f64,
    pub mark_px: f64,
    pub bar_high: f64,
    pub bar_low: f64,
    pub metrics: &'a RegimeMetrics,
    /// Annualized funding APR (%) on grid venue (+ means longs pay shorts)
    pub grid_funding_apr_pct: f64,
    /// Annualized funding APR (%) on overlay venue (+ means longs pay shorts)
    pub overlay_funding_apr_pct: f64,
    /// Elapsed hours since previous funding accrual (0.0 on first eval)
    pub dt_hours: f64,
    /// Execution cost (fee + half-spread) applied to shadow notional delta (e.g. 0.00025 = 2.5bp)
    pub exec_cost_rate: f64,
    pub now_ts_ms: i64,
    /// When Some(reason), cross-engine / same-venue conflict guard blocks shadow/live changes
    pub conflict_reason: Option<String>,
    /// In `OverlayMode::Live`, the actual live exchange position qty currently held on `overlay.venue`.
    /// Must be `None` in Shadow/Backtest mode.
    pub current_live_qty: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct OverlayStepOutcome {
    /// True if phase, conflict state, or shadow position changed meaningfully (triggers event + TG alert)
    pub changed: bool,
    /// Human-readable Chinese action summary when `changed == true`
    pub action_summary: Option<String>,
    /// True when protective adverse-trend state recommends pausing new knife-catching grid entries
    pub suggest_pause_grid_entries: bool,
    /// Signed notional traded in this step in Shadow mode (USD)
    pub traded_notional_usd: f64,
    /// In `OverlayMode::Live`, true when the live exchange position differs from `target_notional_usd`
    /// by more than the required hysteresis band (or requires full flatten to 0).
    pub live_rebalance_needed: bool,
    /// In `OverlayMode::Live`, true for urgent risk-reducing exits (anti-squeeze / breakout exit / neutral flat),
    /// bypassing non-emergency rebalance cooldown.
    pub live_urgent: bool,
    /// Desired phase computed for this step
    pub desired_phase: OverlayPhase,
}

/// Apply a shadow position adjustment cleanly with exact average-entry & realized-PnL accounting.
fn apply_shadow_trade(
    st: &mut OverlayRuntimeState,
    target_notional_usd: f64,
    px: f64,
    exec_cost_rate: f64,
) -> f64 {
    if px <= 0.0 || !px.is_finite() {
        return 0.0;
    }
    let cur_qty = st.shadow_qty;
    let target_qty = target_notional_usd / px;
    let delta_qty = target_qty - cur_qty;
    let traded_usd = (delta_qty * px).abs();
    if traded_usd < 1e-6 {
        return 0.0;
    }

    // Realize PnL if reducing or flipping an existing position
    if cur_qty.abs() > 1e-12 && cur_qty * delta_qty < 0.0 {
        let closed_abs = cur_qty.abs().min(delta_qty.abs());
        let rpnl = if cur_qty > 0.0 {
            (px - st.shadow_avg_entry) * closed_abs
        } else {
            (st.shadow_avg_entry - px) * closed_abs
        };
        st.shadow_realized_pnl_usd += rpnl;
    }

    let next_qty = if target_qty.abs() < 1e-12 {
        0.0
    } else {
        target_qty
    };

    if next_qty.abs() <= 1e-12 {
        st.shadow_avg_entry = 0.0;
    } else if cur_qty.abs() <= 1e-12 || cur_qty * next_qty < 0.0 {
        // Fresh open or flipped direction -> new average entry is current mark
        st.shadow_avg_entry = px;
    } else if next_qty.abs() > cur_qty.abs() {
        // Adding to existing side -> weighted average entry
        let added = next_qty.abs() - cur_qty.abs();
        st.shadow_avg_entry =
            (st.shadow_avg_entry * cur_qty.abs() + px * added) / next_qty.abs();
    }
    // Partial reduction keeps existing shadow_avg_entry unchanged

    st.shadow_qty = next_qty;
    st.shadow_fees_usd += traded_usd * exec_cost_rate;
    st.shadow_trades += 1;
    traded_usd
}

fn update_shadow_mtm(st: &mut OverlayRuntimeState, px: f64) {
    if st.shadow_qty.abs() <= 1e-12 || px <= 0.0 {
        st.shadow_notional_usd = 0.0;
        st.shadow_unrealized_pnl_usd = 0.0;
    } else {
        st.shadow_notional_usd = st.shadow_qty * px;
        st.shadow_unrealized_pnl_usd = if st.shadow_qty > 0.0 {
            (px - st.shadow_avg_entry) * st.shadow_qty
        } else {
            (st.shadow_avg_entry - px) * (-st.shadow_qty)
        };
    }
}

/// Evaluate one step of Scheme 1 ("独立分仓 · 库存死区合成 Put + 跨所正费率底仓 + 上破利润顺势跟单").
///
/// Works symmetrically for:
/// - `Long` grids (short protective hedge, long upside breakout)
/// - `Short` grids (long protective hedge, short downside breakout)
/// - `Neutral` grids (dynamic bidirectional protective hedge opposing accumulated inventory on breakout/trend)
///
/// Supports both `Shadow` (deterministic virtual position accounting) and `Live` (decision + target
/// notional evaluated strictly against `current_live_qty`, leaving actual IOC order execution to `GridEngine`).
pub fn evaluate_overlay_step(
    input: &OverlayEvalInput<'_>,
    st: &mut OverlayRuntimeState,
) -> OverlayStepOutcome {
    let ov = &input.cfg.overlay;
    let is_live = ov.mode == OverlayMode::Live;
    let px = input.mark_px;
    let prev_phase = st.phase;
    let prev_conflict = st.conflict_reason.clone();

    st.last_eval_ts = input.now_ts_ms;
    st.grid_funding_apr_pct = Some(input.grid_funding_apr_pct);
    st.overlay_funding_apr_pct = Some(input.overlay_funding_apr_pct);

    if ov.mode == OverlayMode::Off || px <= 0.0 || !px.is_finite() {
        let mut traded = 0.0;
        if st.shadow_qty.abs() > 1e-12 && px > 0.0 {
            traded = apply_shadow_trade(st, 0.0, px, input.exec_cost_rate);
        }
        update_shadow_mtm(st, px);
        st.phase = OverlayPhase::Off;
        st.target_notional_usd = 0.0;
        st.conflict_reason = None;
        st.suggest_pause_grid_entries = false;
        st.last_reason = "机动合约腿未开启".into();
        let need_live_flat = input.current_live_qty.map(|q| q.abs() > 1e-12).unwrap_or(false);
        return OverlayStepOutcome {
            changed: prev_phase != OverlayPhase::Off || traded > 0.0,
            action_summary: None,
            suggest_pause_grid_entries: false,
            traded_notional_usd: traded,
            live_rebalance_needed: need_live_flat,
            live_urgent: need_live_flat,
            desired_phase: OverlayPhase::Off,
        };
    }

    // 1. Accrue shadow funding on open shadow position (only in Shadow mode; Live mode uses real venue funding!)
    if !is_live && st.shadow_qty.abs() > 1e-12 && input.dt_hours > 0.0 && input.dt_hours < 240.0 {
        let hourly_rate = (input.overlay_funding_apr_pct / 100.0) / (24.0 * 365.0);
        // Positive funding rate: longs pay (-), shorts receive (+)
        let notional = st.shadow_qty.abs() * px;
        let payment = if st.shadow_qty > 0.0 {
            -notional * hourly_rate * input.dt_hours
        } else {
            notional * hourly_rate * input.dt_hours
        };
        st.shadow_funding_usd += payment;
    }
    st.last_funding_ts = input.now_ts_ms;

    // Effective held position in this mode (Shadow uses virtual shadow_qty; Live uses exchange truth!)
    let cur_qty = if is_live {
        input.current_live_qty.unwrap_or(st.live_qty)
    } else {
        st.shadow_qty
    };
    let cur_notional = cur_qty * px;

    // Directional sign:
    // - Long grid => +1.0
    // - Short grid => -1.0
    // - Neutral grid => dynamically derived from actual held grid inventory (>=$5), or 0.0 when flat
    let is_neutral = input.cfg.direction == GridDirection::Neutral;
    let dir_sign = match input.cfg.direction {
        GridDirection::Long => 1.0_f64,
        GridDirection::Short => -1.0_f64,
        GridDirection::Neutral => {
            if input.grid_pos_qty.abs() * px >= 5.0 {
                input.grid_pos_qty.signum()
            } else {
                0.0
            }
        }
    };

    let max_notional = input.max_grid_notional_usd.max(1.0);
    // Held inventory aligned with effective risk direction (>0 means holding directional grid inventory)
    let held_grid_usd = if dir_sign.abs() > 0.5 {
        (input.grid_pos_qty * dir_sign).max(0.0) * px
    } else {
        0.0
    };
    let inv_ratio = (held_grid_usd / max_notional).clamp(0.0, 1.5);
    st.inv_ratio = inv_ratio;

    // Funding spread in favor of holding opposite perp leg on overlay_venue
    let favorable_funding_spread = if dir_sign.abs() > 0.5 {
        dir_sign * (input.overlay_funding_apr_pct - input.grid_funding_apr_pct)
    } else {
        0.0
    };
    st.funding_spread_apr_pct = Some(favorable_funding_spread);

    // 2. Cross-engine / external position conflict guard (NEVER trade or simulate opens on conflicted venue+symbol!)
    if let Some(ref conflict) = input.conflict_reason {
        if !is_live {
            update_shadow_mtm(st, px);
        }
        st.phase = OverlayPhase::ConflictBlocked;
        st.conflict_reason = Some(conflict.clone());
        st.suggest_pause_grid_entries = false;
        st.last_reason = format!("跨引擎冲突拦截: {conflict}");
        let changed = prev_phase != OverlayPhase::ConflictBlocked
            || prev_conflict.as_deref() != Some(conflict.as_str());
        let summary = if changed {
            Some(format!(
                "🚫 冲突拦截（未开机动合约）| {conflict} | 当前网格库存 {:.0}% (${:.1})",
                inv_ratio * 100.0,
                held_grid_usd
            ))
        } else {
            None
        };
        return OverlayStepOutcome {
            changed,
            action_summary: summary,
            suggest_pause_grid_entries: false,
            traded_notional_usd: 0.0,
            live_rebalance_needed: false,
            live_urgent: false,
            desired_phase: OverlayPhase::ConflictBlocked,
        };
    }
    st.conflict_reason = None;

    // Neutral grid currently flat: unwind any residual protective hedge back to 0 cleanly
    if is_neutral && dir_sign == 0.0 {
        st.target_notional_usd = 0.0;
        st.suggest_pause_grid_entries = false;
        let need_close = cur_notional.abs() >= 1.0;
        let mut traded = 0.0;
        if !is_live && need_close {
            traded = apply_shadow_trade(st, 0.0, px, input.exec_cost_rate);
        }
        if !is_live {
            update_shadow_mtm(st, px);
        }
        let reason = if need_close {
            "中性网格持仓已清零，同步回收双向保护对冲".to_string()
        } else {
            "中性网格当前空仓，双向保护待命".to_string()
        };
        let eff_qty_after = if is_live { cur_qty } else { st.shadow_qty };
        st.phase = if eff_qty_after.abs() > 1e-12 {
            OverlayPhase::ProtectiveHedge
        } else {
            OverlayPhase::IdleDeadzone
        };
        st.last_reason = reason.clone();
        let changed = (!is_live && traded > 0.0) || st.phase != prev_phase;
        let mode_tag = if is_live { "实盘信号" } else { "影子信号" };
        let summary = if changed {
            Some(format!(
                "[{}] {} → {} | 目标仓位 $+0.0 | {}",
                mode_tag,
                prev_phase.label_zh(),
                st.phase.label_zh(),
                reason
            ))
        } else {
            None
        };
        return OverlayStepOutcome {
            changed,
            action_summary: summary,
            suggest_pause_grid_entries: false,
            traded_notional_usd: traded,
            live_rebalance_needed: is_live && need_close,
            live_urgent: is_live && need_close,
            desired_phase: OverlayPhase::IdleDeadzone,
        };
    }

    // 3. Regime signals (fallback gracefully if indicators haven't warmed up yet)
    let m = input.metrics;
    let ema_f = if m.ema_fast_2d > 0.0 {
        m.ema_fast_2d
    } else if m.ema_20 > 0.0 {
        m.ema_20
    } else {
        px
    };
    let ema_s = if m.ema_slow_7d > 0.0 {
        m.ema_slow_7d
    } else if m.ema_50 > 0.0 {
        m.ema_50
    } else {
        px
    };
    let er = m.efficiency_ratio_7d;
    let don_hi = if m.donchian_high_10d > 0.0 {
        m.donchian_high_10d
    } else {
        px * 1.05
    };
    let don_lo = if m.donchian_low_10d > 0.0 {
        m.donchian_low_10d
    } else {
        px * 0.95
    };

    let overlay_margin = ov.effective_margin_budget(input.cfg.total_margin_usd);
    let total_capital = input.cfg.total_margin_usd + overlay_margin;

    // Neutral grids disable unilateral carry base & breakout follow (focus strictly on bidirectional protection)
    let allow_carry = !is_neutral && ov.carry_base_enabled;
    let allow_breakout = !is_neutral && ov.breakout_follow_enabled;

    // Sub-toggle #2: Cross-venue positive funding carry base (opposite to grid direction)
    let carry_active = allow_carry
        && favorable_funding_spread >= ov.carry_min_spread_apr
        && (dir_sign * input.overlay_funding_apr_pct) > 0.0;
    let base_carry_usd = if carry_active {
        -dir_sign * ov.carry_base_ratio.clamp(0.05, 0.35) * max_notional
    } else {
        0.0
    };

    // Adverse out-of-range detection (price actually broke beyond the grid boundary against held inventory)
    let (adverse_out_of_range, oor_depth_pct) = if dir_sign > 0.0
        && input.cfg.lower_price > 0.0
        && px < input.cfg.lower_price
    {
        (true, (input.cfg.lower_price - px) / input.cfg.lower_price * 100.0)
    } else if dir_sign < 0.0 && input.cfg.upper_price > 0.0 && px > input.cfg.upper_price {
        (true, (px - input.cfg.upper_price) / input.cfg.upper_price * 100.0)
    } else {
        (false, 0.0)
    };
    let oor_confirm_pct = ov.oor_confirm_pct.clamp(0.2, 10.0);
    let confirmed_oor = adverse_out_of_range && oor_depth_pct >= oor_confirm_pct;

    // Direction-normalized trend checks:
    // - adverse_confirm: price moved AGAINST held inventory beyond slow EMA by >= 2%
    // - favorable_strong: price moved WITH held inventory above slow EMA by >= 2%
    let adverse_confirm = if dir_sign > 0.0 {
        px < ema_s * 0.98 && ema_f < ema_s
    } else {
        px > ema_s * 1.02 && ema_f > ema_s
    };
    let favorable_strong = if dir_sign > 0.0 {
        px > ema_s * 1.02 && ema_f > ema_s
    } else {
        px < ema_s * 0.98 && ema_f < ema_s
    };
    let breakout_triggered = if dir_sign > 0.0 {
        px > don_hi && ema_f > ema_s
    } else {
        px < don_lo && ema_f < ema_s
    };

    // Two clean protective triggers:
    // (1) In-range defense: requires heavy inventory (>= deadzone) AND genuine directional trend (ER >= 0.18)
    //     — eliminates choppy in-range whipsaw (e.g. ER=0.04 inside range)!
    // (2) Confirmed out-of-range protection: once price genuinely breaks beyond the grid bound by >= oor_confirm_pct
    //     with EMA confirmation, protect even lower-inventory adopted/partial positions (e.g. 21% inv HYPE or Neutral ZEC)!
    let min_oor_inv_ok = inv_ratio >= (ov.deadzone_inv_ratio * 0.45).min(0.18)
        || held_grid_usd >= (0.15 * input.cfg.total_margin_usd).max(20.0);
    let trigger_in_range_protect = inv_ratio >= ov.deadzone_inv_ratio && er >= 0.18;
    let trigger_oor_protect = confirmed_oor && min_oor_inv_ok;
    let protective_trigger =
        ov.protective_hedge_enabled && adverse_confirm && held_grid_usd >= 10.0 && (trigger_in_range_protect || trigger_oor_protect);

    let suggest_pause_grid_entries =
        ov.protective_hedge_enabled && adverse_confirm && (er >= 0.22 || confirmed_oor);
    st.suggest_pause_grid_entries = suggest_pause_grid_entries;

    let in_breakout_pos = !is_neutral && cur_qty * dir_sign > 1e-12;
    let neutral_same_side_mismatch = is_neutral && cur_notional * dir_sign > 1.0;
    let hyst_usd = (ov.hysteresis_pct.clamp(0.05, 0.40) * max_notional).max(10.0);
    let small_hyst = (0.04 * total_capital).max(5.0);

    let mut desired_notional = cur_notional;
    let mut desired_phase = st.phase;
    let mut req_hyst = hyst_usd;
    let mut reason = st.last_reason.clone();
    let mut live_urgent = false;

    if neutral_same_side_mismatch {
        // Neutral grid switched inventory side while still holding an old opposite-era overlay -> flatten urgently
        desired_notional = 0.0;
        desired_phase = OverlayPhase::IdleDeadzone;
        req_hyst = 1.0;
        live_urgent = true;
        reason = format!(
            "中性网格持仓方向已切换 (当前持仓 ${:.1} {})，紧急平掉同向残余对冲单",
            held_grid_usd,
            if dir_sign > 0.0 { "多" } else { "空" }
        );
    } else if in_breakout_pos {
        // Sub-toggle #3 active management: track favorable peak/trough and exit on trailing pullback or EMA cross
        let trail_frac = ov.breakout_trail_stop_pct.clamp(2.0, 25.0) / 100.0;
        let hit_exit = if dir_sign > 0.0 {
            st.breakout_peak_px = st.breakout_peak_px.max(input.bar_high.max(px));
            px < st.breakout_peak_px * (1.0 - trail_frac) || px < ema_s * 0.99
        } else {
            st.breakout_peak_px = if st.breakout_peak_px > 0.0 {
                st.breakout_peak_px.min(input.bar_low.min(px))
            } else {
                px
            };
            px > st.breakout_peak_px * (1.0 + trail_frac) || px > ema_s * 1.01
        };

        if !allow_breakout || hit_exit {
            desired_notional = base_carry_usd;
            desired_phase = if carry_active {
                OverlayPhase::CarryBase
            } else {
                OverlayPhase::IdleDeadzone
            };
            req_hyst = if desired_notional.abs() < 1e-6 {
                1.0
            } else {
                small_hyst
            };
            live_urgent = true;
            reason = format!(
                "顺势突破单触发移动止盈/均线离场 (现价 {:.4}, 峰值 {:.4}, EMA7d {:.4})",
                px, st.breakout_peak_px, ema_s
            );
        } else {
            desired_phase = OverlayPhase::BreakoutFollow;
            reason = format!(
                "持顺势突破单中 (仓位 ${:+.1}, 峰值 {:.4}, 移动止盈线 {:.4})",
                cur_notional,
                st.breakout_peak_px,
                if dir_sign > 0.0 {
                    st.breakout_peak_px * (1.0 - trail_frac)
                } else {
                    st.breakout_peak_px * (1.0 + trail_frac)
                }
            );
        }
    } else if allow_breakout
        && inv_ratio <= ov.breakout_max_inv_ratio
        && breakout_triggered
        && er >= ov.breakout_min_er
    {
        // Sub-toggle #3 entry: Grid nearly sold out + confirmed 10d causal breakout + trend efficiency
        let raw_usd = ov.breakout_base_notional_pct * total_capital
            + ov.breakout_profit_mult * input.grid_realized_pnl_usd.max(0.0);
        let capped_usd = raw_usd.min(ov.breakout_cap_notional_pct * total_capital);
        desired_notional = dir_sign * capped_usd;
        desired_phase = OverlayPhase::BreakoutFollow;
        req_hyst = (0.08 * total_capital).max(8.0);
        st.breakout_peak_px = px;
        reason = format!(
            "突破10日通道且库存仅 {:.0}% + ER={:.2}，用网格利润预算开顺势单 ${:+.1}",
            inv_ratio * 100.0,
            er,
            desired_notional
        );
    } else if protective_trigger {
        // Sub-toggle #1 entry/scale: Confirmed adverse trend (in-range high-ER OR true out-of-range breach)
        let ramp_start = (ov.deadzone_inv_ratio - 0.07).max(0.05);
        let inv_ramp = ((inv_ratio - ramp_start) / 0.40).clamp(0.25, 1.0);
        let oor_ramp = if confirmed_oor {
            (0.45 + oor_depth_pct / 15.0).clamp(0.45, 1.0)
        } else {
            0.0
        };
        let ramp = inv_ramp.max(oor_ramp);
        let protect_abs = (ov.max_hedge_ratio.clamp(0.20, 1.0) * held_grid_usd * ramp)
            .max(base_carry_usd.abs())
            .min(max_notional);
        desired_notional = -dir_sign * protect_abs;
        desired_phase = OverlayPhase::ProtectiveHedge;
        // Fresh entry from flat uses `small_hyst` so partial/adopted out-of-range positions aren't
        // blocked by full-grid hysteresis; subsequent scaling of an open hedge uses bounded hysteresis.
        req_hyst = if cur_notional.abs() < 1e-6 {
            small_hyst
        } else {
            hyst_usd.min((held_grid_usd * 0.25).max(small_hyst))
        };
        let dir_label = if dir_sign > 0.0 { "多" } else { "空" };
        let cmp_sym = if dir_sign > 0.0 { "<" } else { ">" };
        reason = if confirmed_oor {
            format!(
                "越界破位保护对冲 (持{dir_label}库存 {:.0}%/${:.1} · 越界 {:.1}% · 现价 {:.4} {cmp_sym} EMA7d {:.4} · ER={:.2})",
                inv_ratio * 100.0,
                held_grid_usd,
                oor_depth_pct,
                px,
                ema_s,
                er
            )
        } else {
            format!(
                "重仓趋势破位保护对冲 (持{dir_label}库存 {:.0}%/${:.1} · 现价 {:.4} {cmp_sym} EMA7d {:.4} · ER={:.2})",
                inv_ratio * 100.0,
                held_grid_usd,
                px,
                ema_s,
                er
            )
        };
    } else if favorable_strong {
        // Strong favorable trend: ALWAYS cut opposite hedge / carry short to 0 so bull runs / V-reversals NEVER squeeze!
        desired_notional = 0.0;
        desired_phase = OverlayPhase::IdleDeadzone;
        req_hyst = 1.0;
        live_urgent = cur_notional.abs() >= 1.0;
        reason = format!(
            "强势顺向趋势 (现价 {:.4} 站稳 EMA7d {:.4})，反向合约清零防轧空",
            px, ema_s
        );
    } else if (cur_notional * (-dir_sign) > base_carry_usd.abs() + small_hyst)
        && (inv_ratio <= (ov.deadzone_inv_ratio - 0.14).max(0.15) || !adverse_confirm)
    {
        // Price recovered out of adverse crash or inventory dropped well below deadzone -> unwind protective hedge
        let recovered = if dir_sign > 0.0 {
            px >= ema_s * 1.01
        } else {
            px <= ema_s * 0.99
        };
        let low_inv_in_range =
            !confirmed_oor && inv_ratio <= (ov.deadzone_inv_ratio - 0.14).max(0.15);
        if recovered || low_inv_in_range {
            desired_notional = base_carry_usd;
            desired_phase = if carry_active {
                OverlayPhase::CarryBase
            } else {
                OverlayPhase::IdleDeadzone
            };
            req_hyst = if desired_notional.abs() < 1e-6 {
                1.0
            } else {
                small_hyst
            };
            live_urgent = true;
            reason = format!(
                "风险解除回归常态 (库存 {:.0}%, 现价 {:.4}, EMA7d {:.4})，回收保护对冲",
                inv_ratio * 100.0,
                px,
                ema_s
            );
        }
    } else if carry_active && cur_notional.abs() < 1e-6 {
        // Calm chop with positive cross-venue funding spread -> enter light carry base
        desired_notional = base_carry_usd;
        desired_phase = OverlayPhase::CarryBase;
        req_hyst = small_hyst;
        reason = format!(
            "跨所正资金费利差 {:+.1}% APR >= {:.1}%，挂轻仓底仓 ${:+.1} 吃息",
            favorable_funding_spread, ov.carry_min_spread_apr, desired_notional
        );
    } else if !carry_active && prev_phase == OverlayPhase::CarryBase {
        // Cross-venue funding spread vanished -> unwind carry base back to 0
        desired_notional = 0.0;
        desired_phase = OverlayPhase::IdleDeadzone;
        req_hyst = 1.0;
        live_urgent = cur_notional.abs() >= 1.0;
        reason = format!(
            "跨所资金费利差收窄至 {:+.1}% APR，撤出吃息底仓归零",
            favorable_funding_spread
        );
    } else if cur_notional.abs() < 1e-6 {
        desired_phase = OverlayPhase::IdleDeadzone;
        reason = if confirmed_oor {
            format!(
                "已越界 {:.1}% 但均线未确认破位 (库存 {:.0}% · 现价 {:.2} vs EMA7d {:.2} · ER={:.2})",
                oor_depth_pct,
                inv_ratio * 100.0,
                px,
                ema_s,
                er
            )
        } else if inv_ratio >= ov.deadzone_inv_ratio {
            format!(
                "高库存待命·区间震荡未达趋势门槛 (库存 {:.0}% >= {:.0}% · 现价 {:.2} vs EMA7d {:.2} · ER={:.2} < 0.18)",
                inv_ratio * 100.0,
                ov.deadzone_inv_ratio * 100.0,
                px,
                ema_s,
                er
            )
        } else {
            format!(
                "震荡死区静默 (库存 {:.0}% < {:.0}% · 跨所费率差 {:+.1}% APR · ER={:.2})",
                inv_ratio * 100.0,
                ov.deadzone_inv_ratio * 100.0,
                favorable_funding_spread,
                er
            )
        };
    }

    st.target_notional_usd = desired_notional;
    let delta_abs = (desired_notional - cur_notional).abs();
    let trigger_rebalance = if desired_notional.abs() < 1e-6 {
        cur_notional.abs() >= 1.0
    } else {
        delta_abs > req_hyst
    };

    let mut traded = 0.0;
    if !is_live && trigger_rebalance {
        traded = apply_shadow_trade(st, desired_notional, px, input.exec_cost_rate);
    }
    if !is_live {
        update_shadow_mtm(st, px);
    }

    // Finalize displayed phase based on active holding (Shadow uses shadow_qty; Live uses live_qty)
    let active_qty = if is_live { cur_qty } else { st.shadow_qty };
    let active_notional = active_qty * px;
    st.phase = if !is_neutral && active_qty * dir_sign > 1e-12 {
        OverlayPhase::BreakoutFollow
    } else if active_qty.abs() > 1e-12 {
        if desired_phase == OverlayPhase::ProtectiveHedge
            || is_neutral
            || active_notional.abs() > base_carry_usd.abs() + small_hyst
        {
            OverlayPhase::ProtectiveHedge
        } else {
            OverlayPhase::CarryBase
        }
    } else {
        OverlayPhase::IdleDeadzone
    };
    st.last_reason = reason.clone();

    let changed = if is_live {
        st.phase != prev_phase
    } else {
        traded > 0.0 || st.phase != prev_phase
    };
    let action_summary = if changed {
        let mode_tag = if is_live { "实盘信号" } else { "影子信号" };
        let pos_lbl = if is_live { "实盘持仓" } else { "影子持仓" };
        Some(format!(
            "[{}] {} → {} | 目标仓位 ${:+.1} ({} ${:+.1}) | {}",
            mode_tag,
            prev_phase.label_zh(),
            st.phase.label_zh(),
            st.target_notional_usd,
            pos_lbl,
            active_notional,
            reason
        ))
    } else {
        None
    };

    OverlayStepOutcome {
        changed,
        action_summary,
        suggest_pause_grid_entries,
        traded_notional_usd: traded,
        live_rebalance_needed: is_live && trigger_rebalance,
        live_urgent: is_live && live_urgent,
        desired_phase,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{GridSpacing, VenueId};

    fn base_cfg() -> GridConfig {
        let mut cfg = GridConfig {
            id: "ov-test".into(),
            name: "BTC Scheme1".into(),
            venue: VenueId::Bulk,
            symbol: "BTC-USD".into(),
            direction: GridDirection::Long,
            spacing: GridSpacing::Geometric,
            lower_price: 36_000.0,
            upper_price: 64_000.0,
            grid_count: 40,
            total_margin_usd: 1_000.0,
            leverage: 5,
            ..GridConfig::default()
        };
        cfg.overlay.mode = OverlayMode::Shadow;
        cfg.overlay.venue = Some(VenueId::Hyperliquid);
        cfg
    }

    #[test]
    fn test_scheme1_deadzone_protective_breakout_and_conflict() {
        let cfg = base_cfg();
        let max_ntl = 1_600.0;
        let mut st = OverlayRuntimeState::default();

        // 1. Calm chop with low inventory (20%) & low funding spread (+3% < 10%) -> stays flat in IdleDeadzone
        let m_chop = RegimeMetrics {
            ema_fast_2d: 50_100.0,
            ema_slow_7d: 50_000.0,
            efficiency_ratio_7d: 0.08,
            donchian_high_10d: 53_000.0,
            donchian_low_10d: 47_000.0,
            ..RegimeMetrics::default()
        };
        let out1 = evaluate_overlay_step(
            &OverlayEvalInput {
                cfg: &cfg,
                max_grid_notional_usd: max_ntl,
                grid_pos_qty: 0.0064, // $320 = 20% inv
                grid_realized_pnl_usd: 25.0,
                mark_px: 50_000.0,
                bar_high: 50_200.0,
                bar_low: 49_800.0,
                metrics: &m_chop,
                grid_funding_apr_pct: 5.0,
                overlay_funding_apr_pct: 8.0,
                dt_hours: 1.0,
                exec_cost_rate: 0.00025,
                now_ts_ms: 1000,
                conflict_reason: None,
                current_live_qty: None,
            },
            &mut st,
        );
        assert_eq!(st.phase, OverlayPhase::IdleDeadzone);
        assert_eq!(st.shadow_qty, 0.0);
        assert!(!out1.suggest_pause_grid_entries);

        // 2. Heavy inventory (66%) + confirmed downtrend (mark < EMA7d*0.98, EMA2d < EMA7d, ER=0.30) -> Protective short!
        let m_bear = RegimeMetrics {
            ema_fast_2d: 46_000.0,
            ema_slow_7d: 48_000.0,
            efficiency_ratio_7d: 0.30,
            donchian_high_10d: 52_000.0,
            donchian_low_10d: 45_000.0,
            ..RegimeMetrics::default()
        };
        let out2 = evaluate_overlay_step(
            &OverlayEvalInput {
                cfg: &cfg,
                max_grid_notional_usd: max_ntl,
                grid_pos_qty: 0.024, // $1,056 = 66% inv
                grid_realized_pnl_usd: 30.0,
                mark_px: 44_000.0,
                bar_high: 44_200.0,
                bar_low: 43_800.0,
                metrics: &m_bear,
                grid_funding_apr_pct: 2.0,
                overlay_funding_apr_pct: 4.0,
                dt_hours: 1.0,
                exec_cost_rate: 0.00025,
                now_ts_ms: 2000,
                conflict_reason: None,
                current_live_qty: None,
            },
            &mut st,
        );
        assert_eq!(st.phase, OverlayPhase::ProtectiveHedge);
        assert!(st.shadow_qty < 0.0, "expected protective short, got {}", st.shadow_qty);
        assert!(out2.suggest_pause_grid_entries);
        assert!(out2.changed);

        // 3. Price crashes further to 38,000 -> shadow short profits strongly!
        let _ = evaluate_overlay_step(
            &OverlayEvalInput {
                cfg: &cfg,
                max_grid_notional_usd: max_ntl,
                grid_pos_qty: 0.024,
                grid_realized_pnl_usd: 30.0,
                mark_px: 38_000.0,
                bar_high: 38_500.0,
                bar_low: 37_800.0,
                metrics: &m_bear,
                grid_funding_apr_pct: 0.0,
                overlay_funding_apr_pct: 0.0,
                dt_hours: 24.0,
                exec_cost_rate: 0.00025,
                now_ts_ms: 3000,
                conflict_reason: None,
                current_live_qty: None,
            },
            &mut st,
        );
        assert!(st.shadow_unrealized_pnl_usd > 80.0);

        // 4. Bull breakout: grid sold out (inv=0%) + price > 10d Donchian High + ER=0.32 -> flips to Long Breakout!
        let m_bull = RegimeMetrics {
            ema_fast_2d: 58_000.0,
            ema_slow_7d: 55_000.0,
            efficiency_ratio_7d: 0.32,
            donchian_high_10d: 60_000.0,
            donchian_low_10d: 50_000.0,
            ..RegimeMetrics::default()
        };
        let out4 = evaluate_overlay_step(
            &OverlayEvalInput {
                cfg: &cfg,
                max_grid_notional_usd: max_ntl,
                grid_pos_qty: 0.0,
                grid_realized_pnl_usd: 120.0,
                mark_px: 61_000.0,
                bar_high: 61_500.0,
                bar_low: 60_500.0,
                metrics: &m_bull,
                grid_funding_apr_pct: 10.0,
                overlay_funding_apr_pct: 12.0,
                dt_hours: 1.0,
                exec_cost_rate: 0.00025,
                now_ts_ms: 4000,
                conflict_reason: None,
                current_live_qty: None,
            },
            &mut st,
        );
        assert_eq!(st.phase, OverlayPhase::BreakoutFollow);
        assert!(st.shadow_qty > 0.0, "expected profit-funded long breakout");
        assert!(out4.changed);

        // 5. Cross-engine conflict guard blocks further trades immediately
        let out5 = evaluate_overlay_step(
            &OverlayEvalInput {
                cfg: &cfg,
                max_grid_notional_usd: max_ntl,
                grid_pos_qty: 0.0,
                grid_realized_pnl_usd: 120.0,
                mark_px: 62_000.0,
                bar_high: 62_500.0,
                bar_low: 61_500.0,
                metrics: &m_bull,
                grid_funding_apr_pct: 10.0,
                overlay_funding_apr_pct: 12.0,
                dt_hours: 1.0,
                exec_cost_rate: 0.00025,
                now_ts_ms: 5000,
                conflict_reason: Some("perp-arb-rs occupies BTC on hyperliquid".into()),
                current_live_qty: None,
            },
            &mut st,
        );
        assert_eq!(st.phase, OverlayPhase::ConflictBlocked);
        assert_eq!(out5.traded_notional_usd, 0.0);
        assert!(out5.changed);
    }

    #[test]
    fn test_choppy_in_range_heavy_inventory_does_not_whipsaw() {
        // Reproduces real Dec 21 bulk-btc-long false trigger: inv=76%, inside [44000, 52000], ER=0.04
        let mut cfg = base_cfg();
        cfg.lower_price = 44_000.0;
        cfg.upper_price = 52_000.0;
        cfg.total_margin_usd = 160.0;
        let mut st = OverlayRuntimeState::default();
        let m_chop_dip = RegimeMetrics {
            ema_fast_2d: 45_600.0,
            ema_slow_7d: 46_034.5,
            efficiency_ratio_7d: 0.04,
            donchian_high_10d: 50_000.0,
            donchian_low_10d: 44_500.0,
            ..RegimeMetrics::default()
        };
        let out = evaluate_overlay_step(
            &OverlayEvalInput {
                cfg: &cfg,
                max_grid_notional_usd: 382.0,
                grid_pos_qty: 0.00642, // ~$289.5 = 76% inv
                grid_realized_pnl_usd: 35.0,
                mark_px: 45_097.4, // STILL INSIDE [44000, 52000]!
                bar_high: 45_200.0,
                bar_low: 45_000.0,
                metrics: &m_chop_dip,
                grid_funding_apr_pct: 10.95,
                overlay_funding_apr_pct: 10.95,
                dt_hours: 1.0,
                exec_cost_rate: 0.00025,
                now_ts_ms: 1000,
                conflict_reason: None,
                current_live_qty: None,
            },
            &mut st,
        );
        assert_eq!(st.phase, OverlayPhase::IdleDeadzone);
        assert_eq!(st.shadow_qty, 0.0, "must NOT short inside range when ER=0.04");
        assert!(!out.suggest_pause_grid_entries);
    }

    #[test]
    fn test_true_out_of_range_low_inventory_and_neutral_bidirectional_protection() {
        // Case A: Adopted HYPE long [73, 82] at mark 65.50 (-10.3% OOR) with only 21% inv_ratio ($332 held)
        let mut hype_cfg = base_cfg();
        hype_cfg.symbol = "HYPE-USD".into();
        hype_cfg.lower_price = 73.0;
        hype_cfg.upper_price = 82.0;
        hype_cfg.total_margin_usd = 400.0;
        let mut st_hype = OverlayRuntimeState::default();
        let m_hype = RegimeMetrics {
            ema_fast_2d: 66.94,
            ema_slow_7d: 67.84,
            efficiency_ratio_7d: 0.03,
            donchian_high_10d: 70.7,
            donchian_low_10d: 63.7,
            ..RegimeMetrics::default()
        };
        let out_hype = evaluate_overlay_step(
            &OverlayEvalInput {
                cfg: &hype_cfg,
                max_grid_notional_usd: 1574.0,
                grid_pos_qty: 5.0768, // ~$332.5 = 21% inv
                grid_realized_pnl_usd: 0.0,
                mark_px: 65.50,
                bar_high: 65.7,
                bar_low: 65.3,
                metrics: &m_hype,
                grid_funding_apr_pct: 10.95,
                overlay_funding_apr_pct: 10.95,
                dt_hours: 1.0,
                exec_cost_rate: 0.00025,
                now_ts_ms: 1000,
                conflict_reason: None,
                current_live_qty: None,
            },
            &mut st_hype,
        );
        assert_eq!(st_hype.phase, OverlayPhase::ProtectiveHedge);
        assert!(st_hype.shadow_qty < 0.0, "OOR long must trigger protective short");
        assert!(out_hype.suggest_pause_grid_entries);

        // Case B: Neutral ZEC [549.57, 795.41] squeezed above upper bound at 935.50 holding -0.26 ZEC short
        let mut zec_cfg = base_cfg();
        zec_cfg.venue = VenueId::Hyperliquid;
        zec_cfg.overlay.venue = Some(VenueId::Bulk);
        zec_cfg.symbol = "ZEC".into();
        zec_cfg.direction = GridDirection::Neutral;
        zec_cfg.lower_price = 549.57;
        zec_cfg.upper_price = 795.41;
        zec_cfg.total_margin_usd = 160.0;
        let mut st_zec = OverlayRuntimeState::default();
        let m_zec_up = RegimeMetrics {
            ema_fast_2d: 845.6,
            ema_slow_7d: 794.6,
            efficiency_ratio_7d: 0.22,
            donchian_high_10d: 930.0,
            donchian_low_10d: 596.0,
            ..RegimeMetrics::default()
        };
        let out_zec = evaluate_overlay_step(
            &OverlayEvalInput {
                cfg: &zec_cfg,
                max_grid_notional_usd: 242.0,
                grid_pos_qty: -0.26, // short squeezed!
                grid_realized_pnl_usd: 13.5,
                mark_px: 935.50,
                bar_high: 936.0,
                bar_low: 934.0,
                metrics: &m_zec_up,
                grid_funding_apr_pct: 10.95,
                overlay_funding_apr_pct: 10.95,
                dt_hours: 1.0,
                exec_cost_rate: 0.00025,
                now_ts_ms: 2000,
                conflict_reason: None,
                current_live_qty: None,
            },
            &mut st_zec,
        );
        assert_eq!(st_zec.phase, OverlayPhase::ProtectiveHedge);
        assert!(
            st_zec.shadow_qty > 0.0,
            "Neutral short squeeze must trigger protective LONG, got {}",
            st_zec.shadow_qty
        );
        assert!(out_zec.suggest_pause_grid_entries);

        // When Neutral grid goes flat -> unwind protective LONG cleanly to 0
        let _ = evaluate_overlay_step(
            &OverlayEvalInput {
                cfg: &zec_cfg,
                max_grid_notional_usd: 242.0,
                grid_pos_qty: 0.0,
                grid_realized_pnl_usd: 13.5,
                mark_px: 760.0,
                bar_high: 765.0,
                bar_low: 755.0,
                metrics: &m_zec_up,
                grid_funding_apr_pct: 10.95,
                overlay_funding_apr_pct: 10.95,
                dt_hours: 1.0,
                exec_cost_rate: 0.00025,
                now_ts_ms: 3000,
                conflict_reason: None,
                current_live_qty: None,
            },
            &mut st_zec,
        );
        assert_eq!(st_zec.phase, OverlayPhase::IdleDeadzone);
        assert_eq!(st_zec.shadow_qty, 0.0);
    }
}
