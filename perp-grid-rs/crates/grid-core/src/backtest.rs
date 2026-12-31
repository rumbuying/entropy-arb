use crate::indicators::{check_trend_pause, compute_regime_metrics};
use crate::overlay::{evaluate_overlay_step, OverlayEvalInput};
use crate::planner::{
    apply_fill_lifo, build_ladder, compute_desired_orders_at_pivot, lots_unrealized_pnl,
    nearest_level_index, preview_grid, resolve_sticky_pivot,
};
use crate::trailing::evaluate_trailing_shift;
use crate::types::{
    BacktestResult, Candle, ExchangeOrder, GridConfig, GridDirection, InstrumentSpec, LotEntry,
    MarketBbo, OutOfRangeMode, OverlayBacktestComparison, OverlayMode, OverlayPhase,
    OverlayRuntimeState, Side, StopMode,
};

/// Pure-Rust event-driven historical perp grid backtester.
/// Uses the EXACT same `build_ladder`, `resolve_sticky_pivot`, `compute_desired_orders_at_pivot`,
/// `apply_fill_lifo`, `evaluate_trailing_shift`, inventory skew, trend/funding guards, and Scheme 1 overlay as live trading!
pub fn run_historical_backtest(
    cfg: &GridConfig,
    spec: &InstrumentSpec,
    candles: &[Candle],
    hourly_funding_rate: f64,
    bars_per_day: f64,
) -> BacktestResult {
    run_historical_backtest_with_overlay(
        cfg,
        spec,
        candles,
        hourly_funding_rate,
        bars_per_day,
        cfg.overlay.mode != OverlayMode::Off,
        None,
    )
}

/// Dual-curve historical backtester comparing Pure Grid vs Grid + Scheme 1 Dynamic Perp Overlay.
pub fn run_historical_backtest_with_overlay(
    cfg: &GridConfig,
    spec: &InstrumentSpec,
    candles: &[Candle],
    hourly_funding_rate: f64,
    bars_per_day: f64,
    compare_overlay: bool,
    overlay_funding_apr_override: Option<f64>,
) -> BacktestResult {
    let err_res = |msg: String| BacktestResult {
        valid: false,
        error: Some(msg),
        candles_used: candles.len(),
        start_ts_ms: candles.first().map(|c| c.ts_ms).unwrap_or(0),
        end_ts_ms: candles.last().map(|c| c.ts_ms).unwrap_or(0),
        start_price: candles.first().map(|c| c.close).unwrap_or(0.0),
        end_price: candles.last().map(|c| c.close).unwrap_or(0.0),
        initial_margin_usd: cfg.total_margin_usd,
        final_equity_usd: cfg.total_margin_usd,
        realized_grid_pnl_usd: 0.0,
        unrealized_pnl_usd: 0.0,
        total_fees_usd: 0.0,
        total_funding_usd: 0.0,
        net_pnl_usd: 0.0,
        roi_pct: 0.0,
        annualized_apr_pct: 0.0,
        max_drawdown_usd: 0.0,
        max_drawdown_pct: 0.0,
        calmar_ratio: 0.0,
        completed_cycles: 0,
        total_fills: 0,
        trailing_shifts: 0,
        stopped_out: false,
        out_of_range_pct: 0.0,
        trend_paused_pct: 0.0,
        equity_curve: Vec::new(),
        overlay: None,
    };

    if candles.len() < 10 {
        return err_res(format!(
            "need at least 10 historical candles, got {}",
            candles.len()
        ));
    }

    let start_px = candles[0].open.max(candles[0].close);
    let preview = preview_grid(cfg, spec, start_px, 0.0);
    if !preview.valid {
        return err_res(preview.errors.join("; "));
    }

    let mut cur_cfg = cfg.clone();
    let mut levels = preview.levels;
    let unit_qty = preview.qty_per_grid;
    let maker_rate = spec.maker_fee_bps / 10_000.0;
    let taker_rate = spec.taker_fee_bps / 10_000.0;

    let mut pos: f64 = 0.0;
    let mut open_lots: Vec<LotEntry> = Vec::new();
    let mut realized_pnl = 0.0;
    let mut total_fees = 0.0;
    let mut total_funding = 0.0;
    let mut completed_cycles: u64 = 0;
    let mut total_fills: u64 = 0;
    let mut trailing_shifts: u32 = 0;
    let mut stopped_out = false;
    let mut out_of_range_bars: usize = 0;
    let mut trend_paused_bars: usize = 0;

    let mut anchor: Option<usize> = Some(nearest_level_index(&levels, start_px));
    let mut resting: Vec<ExchangeOrder> = Vec::new();

    let mut peak_eq = cfg.total_margin_usd;
    let mut max_dd_usd = 0.0;
    let mut max_dd_pct = 0.0;
    let mut curve: Vec<(i64, f64)> = Vec::with_capacity(candles.len());
    let hours_per_bar = (24.0 / bars_per_day.max(1.0)).max(0.01);

    // Optional Scheme 1 dual-curve overlay simulation (evaluated side-by-side on exact same candles!)
    let run_overlay = compare_overlay || cfg.overlay.mode != OverlayMode::Off;
    let mut overlay_cfg = cfg.clone();
    if run_overlay {
        // Historical backtest always evaluates Scheme 1 in deterministic Shadow mode
        overlay_cfg.overlay.mode = OverlayMode::Shadow;
    }
    let overlay_margin_usd = overlay_cfg
        .overlay
        .effective_margin_budget(cfg.total_margin_usd);
    let combined_initial_capital = cfg.total_margin_usd + overlay_margin_usd;
    let grid_funding_apr = hourly_funding_rate * 24.0 * 365.0 * 100.0;
    let overlay_funding_apr = overlay_funding_apr_override.unwrap_or(grid_funding_apr);
    let mut ov_state = OverlayRuntimeState::default();
    let mut combined_peak = combined_initial_capital;
    let mut combined_max_dd_usd = 0.0;
    let mut combined_max_dd_pct = 0.0;
    let mut combined_curve: Vec<(i64, f64)> = if run_overlay {
        Vec::with_capacity(candles.len())
    } else {
        Vec::new()
    };
    let mut ov_protective_bars: usize = 0;
    let mut ov_breakout_bars: usize = 0;
    let mut ov_carry_bars: usize = 0;
    let max_grid_notional = preview.max_notional_usd.max(cfg.total_margin_usd);
    let ov_exec_cost_rate = 0.00025; // 2.5bp realistic cross-venue spread/fee (0bp Lighter + spread)

    let mark_to_market = |px: f64, lots: &[LotEntry], cur_pos: f64| -> f64 {
        if cur_pos.abs() < 1e-12 || lots.is_empty() {
            return 0.0;
        }
        lots_unrealized_pnl(lots, px)
    };

    for (bar_i, bar) in candles.iter().enumerate() {
        // 1. Reconcile resting orders at bar open (if not stopped out)
        if !stopped_out {
            let bbo_open = MarketBbo {
                bid: bar.open,
                ask: bar.open,
                mark: bar.open,
                ts_ms: bar.ts_ms,
            };

            // Trailing shift check
            if let Some(shift) =
                evaluate_trailing_shift(&cur_cfg, spec, bar.open, trailing_shifts)
            {
                cur_cfg.lower_price = shift.new_lower;
                cur_cfg.upper_price = shift.new_upper;
                if shift.new_stop_lower.is_some() {
                    cur_cfg.stop_lower_price = shift.new_stop_lower;
                }
                if shift.new_stop_upper.is_some() {
                    cur_cfg.stop_upper_price = shift.new_stop_upper;
                }
                if let Ok(nl) = build_ladder(
                    cur_cfg.lower_price,
                    cur_cfg.upper_price,
                    cur_cfg.grid_count,
                    cur_cfg.spacing,
                    spec,
                ) {
                    levels = nl;
                    anchor = Some(nearest_level_index(&levels, bar.open));
                    trailing_shifts += shift.steps;
                }
            }

            let out_of_range = bar.open < cur_cfg.lower_price || bar.open > cur_cfg.upper_price;
            if out_of_range {
                out_of_range_bars += 1;
                if cur_cfg.out_of_range == OutOfRangeMode::StopFlat {
                    // Flatten at bar open
                    if pos.abs() > 1e-12 {
                        let close_side = if pos > 0.0 { Side::Sell } else { Side::Buy };
                        let (rpnl, _) = apply_fill_lifo(
                            &mut open_lots,
                            close_side,
                            bar.open,
                            pos.abs(),
                            cur_cfg.direction,
                        );
                        realized_pnl += rpnl;
                        total_fees += pos.abs() * bar.open * taker_rate;
                        pos = 0.0;
                    }
                    resting.clear();
                    stopped_out = true;
                }
            }

            if !stopped_out {
                let mut allow_entries = !out_of_range;
                // Optional trend/knife-catching guard on rolling window
                if allow_entries && cur_cfg.trend_pause_enabled && bar_i >= 16 {
                    let win_start = bar_i.saturating_sub(60);
                    let m = compute_regime_metrics(&candles[win_start..=bar_i], bars_per_day);
                    if check_trend_pause(
                        cur_cfg.direction,
                        &m,
                        cur_cfg.adx_pause_threshold,
                        cur_cfg.flash_drop_pause_pct,
                    )
                    .is_some()
                    {
                        allow_entries = false;
                        trend_paused_bars += 1;
                    }
                }
                // Optional funding guard
                if allow_entries {
                    if let Some(max_f) = cur_cfg.max_adverse_funding_apr {
                        let funding_apr = hourly_funding_rate * 24.0 * 365.0 * 100.0;
                        let adverse = match cur_cfg.direction {
                            GridDirection::Long => funding_apr > max_f,
                            GridDirection::Short => -funding_apr > max_f,
                            GridDirection::Neutral => funding_apr.abs() > max_f,
                        };
                        if adverse {
                            allow_entries = false;
                        }
                    }
                }

                let p = resolve_sticky_pivot(&levels, bbo_open, &resting, spec.tick_size, anchor);
                anchor = Some(p);
                let desired = compute_desired_orders_at_pivot(
                    &cur_cfg,
                    &levels,
                    unit_qty,
                    spec,
                    bbo_open,
                    pos,
                    allow_entries,
                    p,
                );
                resting = desired
                    .into_iter()
                    .filter(|d| !d.suppressed_by_bbo)
                    .map(|d| ExchangeOrder {
                        venue: spec.venue,
                        symbol: spec.symbol.clone(),
                        order_id: format!("bt-{bar_i}-{}", d.level_index),
                        client_order_id: None,
                        side: d.side,
                        price: d.price,
                        qty: d.qty,
                        filled_qty: 0.0,
                        reduce_only: d.reduce_only,
                        is_stop: false,
                        trigger_price: None,
                        status: "resting".into(),
                        ts_ms: bar.ts_ms,
                    })
                    .collect();

                // 2. Simulate intra-bar price traversal (realistic path: green bar O->L->H->C, red bar O->H->L->C)
                let path: [(f64, f64); 3] = if bar.close >= bar.open {
                    [(bar.open, bar.low), (bar.low, bar.high), (bar.high, bar.close)]
                } else {
                    [(bar.open, bar.high), (bar.high, bar.low), (bar.low, bar.close)]
                };

                for (p0, p1) in path {
                    if stopped_out {
                        break;
                    }
                    let seg_lo = p0.min(p1);
                    let seg_hi = p0.max(p1);

                    // Check stop-loss trigger
                    if cur_cfg.stop_mode != StopMode::None && pos.abs() > 1e-12 {
                        let hit_lower = cur_cfg
                            .stop_lower_price
                            .map(|sp| pos > 0.0 && seg_lo <= sp)
                            .unwrap_or(false);
                        let hit_upper = cur_cfg
                            .stop_upper_price
                            .map(|sp| pos < 0.0 && seg_hi >= sp)
                            .unwrap_or(false);
                        if hit_lower || hit_upper {
                            let stop_px = if hit_lower {
                                cur_cfg.stop_lower_price.unwrap()
                            } else {
                                cur_cfg.stop_upper_price.unwrap()
                            };
                            let close_side = if pos > 0.0 { Side::Sell } else { Side::Buy };
                            let (rpnl, _) = apply_fill_lifo(
                                &mut open_lots,
                                close_side,
                                stop_px,
                                pos.abs(),
                                cur_cfg.direction,
                            );
                            realized_pnl += rpnl;
                            total_fees += pos.abs() * stop_px * taker_rate;
                            pos = 0.0;
                            resting.clear();
                            stopped_out = true;
                            break;
                        }
                    }

                    // Fill any resting limit orders touched along segment p0 -> p1 in directional order
                    let mut triggered: Vec<usize> = resting
                        .iter()
                        .enumerate()
                        .filter(|(_, o)| match o.side {
                            Side::Buy => p1 <= o.price && o.price <= seg_hi,
                            Side::Sell => p1 >= o.price && o.price >= seg_lo,
                        })
                        .map(|(i, _)| i)
                        .collect();
                    // Process in natural traversal order
                    triggered.sort_by(|&a, &b| {
                        let da = (resting[a].price - p0).abs();
                        let db = (resting[b].price - p0).abs();
                        da.total_cmp(&db)
                    });

                    if !triggered.is_empty() {
                        let mut filled_set = vec![false; resting.len()];
                        let mut new_refills = Vec::new();
                        for idx in triggered {
                            let o = resting[idx].clone();
                            let fill_qty = if o.reduce_only {
                                o.qty.min(pos.abs())
                            } else {
                                o.qty
                            };
                            if fill_qty <= 1e-12 {
                                filled_set[idx] = true;
                                continue;
                            }
                            filled_set[idx] = true;
                            let (rpnl, closed_q) = apply_fill_lifo(
                                &mut open_lots,
                                o.side,
                                o.price,
                                fill_qty,
                                cur_cfg.direction,
                            );
                            realized_pnl += rpnl;
                            if closed_q > 1e-12 {
                                completed_cycles += 1;
                            }
                            pos += match o.side {
                                Side::Buy => fill_qty,
                                Side::Sell => -fill_qty,
                            };
                            if pos.abs() < 1e-12 {
                                pos = 0.0;
                            }
                            total_fees += fill_qty * o.price * maker_rate;
                            total_fills += 1;
                            let lvl_i = nearest_level_index(&levels, o.price);
                            anchor = Some(lvl_i);

                            // Immediate adjacent refill so intra-bar bounce can harvest profit realistically
                            let next_lvl = match o.side {
                                Side::Buy if lvl_i + 1 < levels.len() => Some((lvl_i + 1, Side::Sell, cur_cfg.direction == GridDirection::Long)),
                                Side::Sell if lvl_i > 0 && allow_entries => Some((lvl_i - 1, Side::Buy, cur_cfg.direction == GridDirection::Short)),
                                _ => None,
                            };
                            if let Some((nl, nside, nro)) = next_lvl {
                                new_refills.push(ExchangeOrder {
                                    venue: spec.venue,
                                    symbol: spec.symbol.clone(),
                                    order_id: format!("bt-refill-{bar_i}-{nl}"),
                                    client_order_id: None,
                                    side: nside,
                                    price: levels[nl],
                                    qty: fill_qty,
                                    filled_qty: 0.0,
                                    reduce_only: nro,
                                    is_stop: false,
                                    trigger_price: None,
                                    status: "resting".into(),
                                    ts_ms: bar.ts_ms,
                                });
                            }
                        }
                        let mut kept = Vec::with_capacity(resting.len() + new_refills.len());
                        for (i, o) in resting.into_iter().enumerate() {
                            if !filled_set[i] {
                                kept.push(o);
                            }
                        }
                        kept.extend(new_refills);
                        resting = kept;
                    }
                }
            }
        }

        // 3. Accrue perpetual funding on open position for this bar
        if pos.abs() > 1e-12 && hourly_funding_rate.abs() > 1e-12 {
            // Positive funding_rate: longs pay (-), shorts receive (+)
            let notional = pos.abs() * bar.close;
            let payment = if pos > 0.0 {
                -notional * hourly_funding_rate * hours_per_bar
            } else {
                notional * hourly_funding_rate * hours_per_bar
            };
            total_funding += payment;
        }

        // 4. Mark-to-market equity & drawdown
        let upnl = mark_to_market(bar.close, &open_lots, pos);
        let equity = cfg.total_margin_usd + realized_pnl + upnl + total_funding - total_fees;
        if equity > peak_eq {
            peak_eq = equity;
        }
        let dd = (peak_eq - equity).max(0.0);
        if dd > max_dd_usd {
            max_dd_usd = dd;
            if peak_eq > 1e-6 {
                max_dd_pct = (dd / peak_eq) * 100.0;
            }
        }
        curve.push((bar.ts_ms, equity));

        // 5. Evaluate Scheme 1 Overlay step on the exact same bar (strictly causal)
        if run_overlay {
            let win_len = ((10.0 * bars_per_day.max(1.0)).round() as usize + 12).min(candles.len());
            let win_start = bar_i.saturating_sub(win_len);
            let m = compute_regime_metrics(&candles[win_start..=bar_i], bars_per_day);
            let _out = evaluate_overlay_step(
                &OverlayEvalInput {
                    cfg: &overlay_cfg,
                    max_grid_notional_usd: max_grid_notional,
                    grid_pos_qty: pos,
                    grid_realized_pnl_usd: realized_pnl,
                    mark_px: bar.close,
                    bar_high: bar.high,
                    bar_low: bar.low,
                    metrics: &m,
                    grid_funding_apr_pct: grid_funding_apr,
                    overlay_funding_apr_pct: overlay_funding_apr,
                    dt_hours: if bar_i == 0 { 0.0 } else { hours_per_bar },
                    exec_cost_rate: ov_exec_cost_rate,
                    now_ts_ms: bar.ts_ms,
                    conflict_reason: None,
                    current_live_qty: None,
                },
                &mut ov_state,
            );
            match ov_state.phase {
                OverlayPhase::ProtectiveHedge => ov_protective_bars += 1,
                OverlayPhase::BreakoutFollow => ov_breakout_bars += 1,
                OverlayPhase::CarryBase => ov_carry_bars += 1,
                _ => {}
            }
            // Isolated overlay cap: overlay sub-account cannot lose more than its dedicated margin budget!
            let ov_net = ov_state.shadow_net_pnl_usd().max(-overlay_margin_usd);
            let comb_eq = (equity + overlay_margin_usd + ov_net).max(0.0);
            if comb_eq > combined_peak {
                combined_peak = comb_eq;
            }
            let cdd = (combined_peak - comb_eq).max(0.0);
            if cdd > combined_max_dd_usd {
                combined_max_dd_usd = cdd;
                if combined_peak > 1e-6 {
                    combined_max_dd_pct = (cdd / combined_peak) * 100.0;
                }
            }
            combined_curve.push((bar.ts_ms, comb_eq));
        }
    }

    let last_bar = *candles.last().unwrap();
    let final_upnl = mark_to_market(last_bar.close, &open_lots, pos);
    let net_pnl = realized_pnl + final_upnl + total_funding - total_fees;
    let final_eq = cfg.total_margin_usd + net_pnl;
    let roi_pct = if cfg.total_margin_usd > 0.0 {
        (net_pnl / cfg.total_margin_usd) * 100.0
    } else {
        0.0
    };
    let elapsed_days = ((last_bar.ts_ms - candles[0].ts_ms) as f64 / 86_400_000.0).max(0.25);
    let annualized_apr_pct = roi_pct * (365.0 / elapsed_days);
    let calmar_ratio = if max_dd_pct > 0.1 {
        annualized_apr_pct / max_dd_pct
    } else if annualized_apr_pct > 0.0 {
        99.0
    } else {
        0.0
    };

    // Downsample curve to <= 120 points for crisp SVG rendering (using identical step for both curves!)
    let ds_step = if curve.len() > 120 {
        (curve.len() as f64 / 120.0).ceil().max(1.0) as usize
    } else {
        1
    };
    let downsample = |src: Vec<(i64, f64)>| -> Vec<(i64, f64)> {
        if src.len() <= 120 {
            return src;
        }
        let mut ds: Vec<(i64, f64)> = src.iter().step_by(ds_step).copied().collect();
        if let Some(&last_pt) = src.last() {
            if ds.last().map(|p| p.0) != Some(last_pt.0) {
                ds.push(last_pt);
            }
        }
        ds
    };
    let equity_curve = downsample(curve);

    let overlay_summary = if run_overlay {
        let ov_net = ov_state.shadow_net_pnl_usd().max(-overlay_margin_usd);
        let comb_net = net_pnl + ov_net;
        let comb_final = (combined_initial_capital + comb_net).max(0.0);
        let comb_roi = if combined_initial_capital > 0.0 {
            (comb_net / combined_initial_capital) * 100.0
        } else {
            0.0
        };
        let comb_apr = comb_roi * (365.0 / elapsed_days);
        let comb_calmar = if combined_max_dd_pct > 0.1 {
            comb_apr / combined_max_dd_pct
        } else if comb_apr > 0.0 {
            99.0
        } else {
            0.0
        };
        let dir_sign = match cfg.direction {
            GridDirection::Short => -1.0,
            _ => 1.0,
        };
        Some(OverlayBacktestComparison {
            overlay_margin_usd,
            combined_initial_capital_usd: combined_initial_capital,
            combined_final_equity_usd: comb_final,
            combined_net_pnl_usd: comb_net,
            combined_roi_pct: comb_roi,
            combined_annualized_apr_pct: comb_apr,
            combined_max_drawdown_usd: combined_max_dd_usd,
            combined_max_drawdown_pct: combined_max_dd_pct,
            combined_calmar_ratio: comb_calmar,
            overlay_net_pnl_usd: ov_net,
            overlay_realized_pnl_usd: ov_state.shadow_realized_pnl_usd,
            overlay_unrealized_pnl_usd: ov_state.shadow_unrealized_pnl_usd,
            overlay_funding_usd: ov_state.shadow_funding_usd,
            overlay_fees_usd: ov_state.shadow_fees_usd,
            overlay_trades: ov_state.shadow_trades,
            protective_bars_pct: (ov_protective_bars as f64 / candles.len() as f64) * 100.0,
            breakout_bars_pct: (ov_breakout_bars as f64 / candles.len() as f64) * 100.0,
            carry_bars_pct: (ov_carry_bars as f64 / candles.len() as f64) * 100.0,
            grid_funding_apr_used: grid_funding_apr,
            overlay_funding_apr_used: overlay_funding_apr,
            funding_spread_apr_used: dir_sign * (overlay_funding_apr - grid_funding_apr),
            combined_equity_curve: downsample(combined_curve),
        })
    } else {
        None
    };

    BacktestResult {
        valid: true,
        error: None,
        candles_used: candles.len(),
        start_ts_ms: candles[0].ts_ms,
        end_ts_ms: last_bar.ts_ms,
        start_price: start_px,
        end_price: last_bar.close,
        initial_margin_usd: cfg.total_margin_usd,
        final_equity_usd: final_eq,
        realized_grid_pnl_usd: realized_pnl,
        unrealized_pnl_usd: final_upnl,
        total_fees_usd: total_fees,
        total_funding_usd: total_funding,
        net_pnl_usd: net_pnl,
        roi_pct,
        annualized_apr_pct,
        max_drawdown_usd: max_dd_usd,
        max_drawdown_pct: max_dd_pct,
        calmar_ratio,
        completed_cycles,
        total_fills,
        trailing_shifts,
        stopped_out,
        out_of_range_pct: (out_of_range_bars as f64 / candles.len() as f64) * 100.0,
        trend_paused_pct: (trend_paused_bars as f64 / candles.len() as f64) * 100.0,
        equity_curve,
        overlay: overlay_summary,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{GridSpacing, VenueId};

    #[test]
    fn test_historical_backtest_oscillating_profit() {
        let spec = InstrumentSpec {
            venue: VenueId::Bulk,
            symbol: "BTC-USD".into(),
            base_asset: "BTC".into(),
            quote_asset: "USD".into(),
            tick_size: 0.01,
            qty_step: 1e-8,
            price_decimals: 2,
            size_decimals: 8,
            min_qty: 0.0001,
            min_notional: 5.0,
            max_leverage: 40,
            maker_fee_bps: 0.0,
            taker_fee_bps: 2.5,
            market_id: 1,
        };
        let cfg = GridConfig {
            id: "bt-1".into(),
            name: "BT".into(),
            venue: VenueId::Bulk,
            symbol: "BTC-USD".into(),
            direction: GridDirection::Long,
            spacing: GridSpacing::Geometric,
            lower_price: 44_000.0,
            upper_price: 52_000.0,
            grid_count: 16,
            total_margin_usd: 200.0,
            leverage: 5,
            ..GridConfig::default()
        };

        // 72 hourly oscillating candles between 46,000 and 49,000
        let candles: Vec<Candle> = (0..72)
            .map(|i| {
                let phase = (i as f64 * 0.9).sin();
                let mid = 47_500.0 + phase * 1_400.0;
                Candle {
                    ts_ms: 1_700_000_000_000 + i * 3_600_000,
                    open: mid - 200.0,
                    high: mid + 500.0,
                    low: mid - 500.0,
                    close: mid + 100.0,
                    volume: 100.0,
                }
            })
            .collect();

        let res = run_historical_backtest(&cfg, &spec, &candles, 0.00001, 24.0);
        assert!(res.valid, "err: {:?}", res.error);
        assert!(res.completed_cycles >= 3, "expected >=3 cycles, got {}", res.completed_cycles);
        assert!(res.realized_grid_pnl_usd > 0.0);
        assert!(!res.equity_curve.is_empty());

        // Dual-curve Scheme 1 comparison on a crashing downtrend (50,000 -> 34,000)
        let crash: Vec<Candle> = (0..220)
            .map(|i| {
                let px = (50_000.0 - (i as f64) * 75.0).max(34_000.0);
                Candle {
                    ts_ms: 1_700_000_000_000 + i * 3_600_000,
                    open: px + 40.0,
                    high: px + 80.0,
                    low: px - 60.0,
                    close: px,
                    volume: 100.0,
                }
            })
            .collect();
        let res_ov = run_historical_backtest_with_overlay(&cfg, &spec, &crash, 0.00001, 24.0, true, Some(15.0));
        assert!(res_ov.valid);
        let ov = res_ov.overlay.expect("overlay comparison present");
        assert_eq!(ov.combined_equity_curve.len(), res_ov.equity_curve.len());
        assert!(ov.protective_bars_pct > 10.0, "expected protective hedge activation in crash");
        assert!(ov.overlay_net_pnl_usd > 0.0, "protective short should profit in crash, got {}", ov.overlay_net_pnl_usd);
        assert!(ov.combined_max_drawdown_pct < res_ov.max_drawdown_pct);

        // Bull breakout test: verifies causal 10d Donchian breakout triggers BreakoutFollow in backtest!
        let bull: Vec<Candle> = (0..320)
            .map(|i| {
                let px = if i < 200 {
                    47_000.0 + ((i as f64 * 0.4).sin()) * 600.0
                } else {
                    47_600.0 + ((i - 200) as f64) * 180.0
                };
                Candle {
                    ts_ms: 1_700_000_000_000 + i * 3_600_000,
                    open: px - 30.0,
                    high: px + 80.0,
                    low: px - 80.0,
                    close: px,
                    volume: 100.0,
                }
            })
            .collect();
        let res_bull =
            run_historical_backtest_with_overlay(&cfg, &spec, &bull, 0.00001, 24.0, true, Some(10.0));
        assert!(res_bull.valid);
        let ov_bull = res_bull.overlay.expect("bull overlay comparison present");
        assert!(
            ov_bull.breakout_bars_pct > 5.0,
            "expected causal 10d Donchian breakout follow to activate, got {}%",
            ov_bull.breakout_bars_pct
        );
        assert!(
            ov_bull.overlay_net_pnl_usd > 0.0,
            "bull breakout leg should profit on strong upside trend, got {}",
            ov_bull.overlay_net_pnl_usd
        );

        // Neutral grid upside squeeze test: verifies bidirectional protective LONG triggers on Neutral!
        let mut neutral_cfg = cfg.clone();
        neutral_cfg.direction = GridDirection::Neutral;
        let res_neu = run_historical_backtest_with_overlay(
            &neutral_cfg,
            &spec,
            &bull,
            0.00001,
            24.0,
            true,
            Some(10.0),
        );
        assert!(res_neu.valid);
        let ov_neu = res_neu.overlay.expect("neutral overlay comparison present");
        assert!(
            res_neu.unrealized_pnl_usd < -10.0,
            "squeezed neutral short grid must report negative unrealized PnL, got {}",
            res_neu.unrealized_pnl_usd
        );
        assert!(
            ov_neu.protective_bars_pct > 5.0,
            "expected neutral short-squeeze protective LONG to activate, got {}%",
            ov_neu.protective_bars_pct
        );
        assert!(
            ov_neu.overlay_net_pnl_usd > 0.0,
            "protective LONG on squeezed neutral grid should profit, got {}",
            ov_neu.overlay_net_pnl_usd
        );
        assert!(
            ov_neu.combined_max_drawdown_pct < res_neu.max_drawdown_pct,
            "protective LONG should cut neutral squeeze drawdown ({:.1}% vs {:.1}%)",
            ov_neu.combined_max_drawdown_pct,
            res_neu.max_drawdown_pct
        );
    }
}
