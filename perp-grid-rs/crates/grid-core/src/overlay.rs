use crate::types::{
    GridConfig, GridDirection, OverlayMode, OverlayPhase, OverlayRuntimeState, RegimeMetrics,
};

/// Input snapshot for a single deterministic Scheme 1 overlay evaluation step
/// (shared verbatim between historical backtester and live shadow/runtime engine!).
#[derive(Debug, Clone)]
pub struct OverlayEvalInput<'a> {
    pub cfg: &'a GridConfig,
    /// Planned maximum notional of the grid (M_max = qty_per_grid * N * avg_px)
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
}

#[derive(Debug, Clone)]
pub struct OverlayStepOutcome {
    /// True if phase, conflict state, or shadow position changed meaningfully (triggers event + TG alert)
    pub changed: bool,
    /// Human-readable Chinese action summary when `changed == true`
    pub action_summary: Option<String>,
    /// True when protective adverse-trend state recommends pausing new knife-catching grid entries
    pub suggest_pause_grid_entries: bool,
    /// Signed notional traded in this step (USD)
    pub traded_notional_usd: f64,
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
/// Works symmetrically for `Long` grids (short protective hedge, long upside breakout)
/// and `Short` grids (long protective hedge, short downside breakout).
/// `Neutral` grids remain flat on the overlay leg with an explicit status note.
pub fn evaluate_overlay_step(
    input: &OverlayEvalInput<'_>,
    st: &mut OverlayRuntimeState,
) -> OverlayStepOutcome {
    let ov = &input.cfg.overlay;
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
        st.last_reason = "机动合约腿未开启".into();
        return OverlayStepOutcome {
            changed: prev_phase != OverlayPhase::Off || traded > 0.0,
            action_summary: None,
            suggest_pause_grid_entries: false,
            traded_notional_usd: traded,
        };
    }

    // 1. Accrue shadow funding on open shadow position
    if st.shadow_qty.abs() > 1e-12 && input.dt_hours > 0.0 && input.dt_hours < 240.0 {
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

    // Directional sign: +1 for Long grid, -1 for Short grid
    let dir_sign = match input.cfg.direction {
        GridDirection::Long => 1.0_f64,
        GridDirection::Short => -1.0_f64,
        GridDirection::Neutral => {
            update_shadow_mtm(st, px);
            st.phase = OverlayPhase::IdleDeadzone;
            st.target_notional_usd = 0.0;
            st.last_reason = "中性网格暂不叠加单边机动合约腿".into();
            return OverlayStepOutcome {
                changed: prev_phase != st.phase,
                action_summary: None,
                suggest_pause_grid_entries: false,
                traded_notional_usd: 0.0,
            };
        }
    };

    // Funding spread in favor of holding opposite perp leg on overlay_venue:
    // - Long grid holds SHORT overlay -> favorable when overlay funding APR > grid funding APR (or high positive overlay funding)
    // - Short grid holds LONG overlay -> favorable when overlay funding APR < grid funding APR (negative overlay funding)
    let favorable_funding_spread = dir_sign * (input.overlay_funding_apr_pct - input.grid_funding_apr_pct);
    st.funding_spread_apr_pct = Some(favorable_funding_spread);

    let max_notional = input.max_grid_notional_usd.max(1.0);
    // Held inventory aligned with grid direction (>0 means holding grid inventory)
    let held_grid_usd = (input.grid_pos_qty * dir_sign).max(0.0) * px;
    let inv_ratio = (held_grid_usd / max_notional).clamp(0.0, 1.5);
    st.inv_ratio = inv_ratio;

    // 2. Cross-engine / external position conflict guard (NEVER trade or simulate opens on conflicted venue+symbol!)
    if let Some(ref conflict) = input.conflict_reason {
        update_shadow_mtm(st, px);
        st.phase = OverlayPhase::ConflictBlocked;
        st.conflict_reason = Some(conflict.clone());
        st.last_reason = format!("跨引擎冲突拦截: {conflict}");
        let changed = prev_phase != OverlayPhase::ConflictBlocked || prev_conflict.as_deref() != Some(conflict.as_str());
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
        };
    }
    st.conflict_reason = None;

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

    // Sub-toggle #2: Cross-venue positive funding carry base (opposite to grid direction)
    let carry_active = ov.carry_base_enabled
        && favorable_funding_spread >= ov.carry_min_spread_apr
        && (dir_sign * input.overlay_funding_apr_pct) > 0.0;
    let base_carry_usd = if carry_active {
        -dir_sign * ov.carry_base_ratio.clamp(0.05, 0.35) * max_notional
    } else {
        0.0
    };

    // Direction-normalized trend checks:
    // - adverse_confirm: price moved AGAINST grid (down for Long grid, up for Short grid) below slow EMA by >= 2%
    // - favorable_strong: price moved WITH grid above slow EMA by >= 2%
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

    let suggest_pause_grid_entries =
        ov.protective_hedge_enabled && adverse_confirm && er > 0.26;

    // Current shadow position signed notional
    let cur_notional = st.shadow_qty * px;
    let in_breakout_pos = st.shadow_qty * dir_sign > 1e-12;
    let hyst_usd = (ov.hysteresis_pct.clamp(0.05, 0.40) * max_notional).max(10.0);
    let small_hyst = (0.04 * total_capital).max(5.0);

    let mut desired_notional = cur_notional;
    let mut desired_phase = st.phase;
    let mut req_hyst = hyst_usd;
    let mut reason = st.last_reason.clone();

    if in_breakout_pos {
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

        if !ov.breakout_follow_enabled || hit_exit {
            desired_notional = base_carry_usd;
            desired_phase = if carry_active {
                OverlayPhase::CarryBase
            } else {
                OverlayPhase::IdleDeadzone
            };
            req_hyst = small_hyst;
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
    } else if ov.breakout_follow_enabled
        && inv_ratio <= ov.breakout_max_inv_ratio
        && breakout_triggered
        && er >= ov.breakout_min_er
    {
        // Sub-toggle #3 entry: Grid nearly sold out + confirmed 10d breakout + trend efficiency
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
    } else if ov.protective_hedge_enabled
        && adverse_confirm
        && inv_ratio >= ov.deadzone_inv_ratio
        && (er >= 0.18 || inv_ratio >= (ov.deadzone_inv_ratio + 0.20).min(0.85))
    {
        // Sub-toggle #1 entry/scale: Heavy inventory + confirmed adverse slow trend -> Protective opposite perp
        let ramp_start = (ov.deadzone_inv_ratio - 0.07).max(0.05);
        let ramp = ((inv_ratio - ramp_start) / 0.40).clamp(0.25, 1.0);
        let protect_abs = (ov.max_hedge_ratio.clamp(0.20, 1.0) * held_grid_usd * ramp)
            .max(base_carry_usd.abs())
            .min(max_notional);
        desired_notional = -dir_sign * protect_abs;
        desired_phase = OverlayPhase::ProtectiveHedge;
        req_hyst = hyst_usd;
        reason = format!(
            "重仓破位触发保护对冲 (库存 {:.0}%/${:.1}, 现价 {:.4} < EMA7d {:.4}, ER={:.2})",
            inv_ratio * 100.0,
            held_grid_usd,
            px,
            ema_s,
            er
        );
    } else if favorable_strong {
        // Strong favorable trend: ALWAYS cut opposite hedge / carry short to 0 so bull runs NEVER squeeze!
        desired_notional = 0.0;
        desired_phase = OverlayPhase::IdleDeadzone;
        req_hyst = small_hyst;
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
        if recovered || inv_ratio <= (ov.deadzone_inv_ratio - 0.14).max(0.15) {
            desired_notional = base_carry_usd;
            desired_phase = if carry_active {
                OverlayPhase::CarryBase
            } else {
                OverlayPhase::IdleDeadzone
            };
            req_hyst = small_hyst;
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
        req_hyst = small_hyst;
        reason = format!(
            "跨所资金费利差收窄至 {:+.1}% APR，撤出吃息底仓归零",
            favorable_funding_spread
        );
    } else if cur_notional.abs() < 1e-6 {
        desired_phase = OverlayPhase::IdleDeadzone;
        reason = if inv_ratio >= ov.deadzone_inv_ratio {
            format!(
                "高库存待命·趋势未确认破位 (库存 {:.0}% >= {:.0}% · 现价 {:.2} vs EMA7d {:.2} · 费率差 {:+.1}% APR · ER={:.2})",
                inv_ratio * 100.0,
                ov.deadzone_inv_ratio * 100.0,
                px,
                ema_s,
                favorable_funding_spread,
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
    let mut traded = 0.0;
    if delta_abs > req_hyst {
        traded = apply_shadow_trade(st, desired_notional, px, input.exec_cost_rate);
    }
    update_shadow_mtm(st, px);

    // Finalize displayed phase based on actual shadow holding
    st.phase = if st.shadow_qty * dir_sign > 1e-12 {
        OverlayPhase::BreakoutFollow
    } else if st.shadow_qty.abs() > 1e-12 {
        if desired_phase == OverlayPhase::ProtectiveHedge
            || st.shadow_notional_usd.abs() > base_carry_usd.abs() + small_hyst
        {
            OverlayPhase::ProtectiveHedge
        } else {
            OverlayPhase::CarryBase
        }
    } else {
        OverlayPhase::IdleDeadzone
    };
    st.last_reason = reason.clone();

    let changed = traded > 0.0 || st.phase != prev_phase;
    let action_summary = if changed {
        let mode_tag = if ov.mode == OverlayMode::Shadow {
            "影子信号"
        } else {
            "实盘信号"
        };
        Some(format!(
            "[{}] {} → {} | 目标仓位 ${:+.1} (影子持仓 ${:+.1}) | {}",
            mode_tag,
            prev_phase.label_zh(),
            st.phase.label_zh(),
            st.target_notional_usd,
            st.shadow_notional_usd,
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
            },
            &mut st,
        );
        assert_eq!(st.phase, OverlayPhase::IdleDeadzone);
        assert_eq!(st.shadow_qty, 0.0);
        assert!(!out1.suggest_pause_grid_entries);

        // 2. Heavy inventory (65%) + confirmed downtrend (mark < EMA7d*0.98, EMA2d < EMA7d, ER=0.30) -> Protective short!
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
            },
            &mut st,
        );
        assert_eq!(st.phase, OverlayPhase::ConflictBlocked);
        assert_eq!(out5.traded_notional_usd, 0.0);
        assert!(out5.changed);
    }
}
