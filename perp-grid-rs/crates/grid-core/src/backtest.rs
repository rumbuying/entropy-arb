use crate::indicators::{check_trend_pause, compute_regime_metrics};
use crate::planner::{
    apply_fill_fifo, build_ladder, compute_desired_orders_at_pivot, nearest_level_index,
    preview_grid, resolve_sticky_pivot,
};
use crate::trailing::evaluate_trailing_shift;
use crate::types::{
    BacktestResult, Candle, ExchangeOrder, GridConfig, GridDirection, InstrumentSpec, LotEntry,
    MarketBbo, OutOfRangeMode, Side, StopMode,
};

/// Pure-Rust event-driven historical perp grid backtester.
/// Uses the EXACT same `build_ladder`, `resolve_sticky_pivot`, `compute_desired_orders_at_pivot`,
/// `apply_fill_fifo`, `evaluate_trailing_shift`, inventory skew, and trend/funding guards as live trading!
pub fn run_historical_backtest(
    cfg: &GridConfig,
    spec: &InstrumentSpec,
    candles: &[Candle],
    hourly_funding_rate: f64,
    bars_per_day: f64,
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

    let mark_to_market = |px: f64, lots: &[LotEntry], cur_pos: f64| -> f64 {
        if cur_pos.abs() < 1e-12 || lots.is_empty() {
            return 0.0;
        }
        let tot_q: f64 = lots.iter().map(|l| l.qty).sum();
        if tot_q <= 1e-12 {
            return 0.0;
        }
        let avg_entry: f64 = lots.iter().map(|l| l.price * l.qty).sum::<f64>() / tot_q;
        if cur_pos > 0.0 {
            (px - avg_entry) * cur_pos
        } else {
            (avg_entry - px) * (-cur_pos)
        }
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
                        let (rpnl, _) = apply_fill_fifo(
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
                            let (rpnl, _) = apply_fill_fifo(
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
                            let (rpnl, closed_q) = apply_fill_fifo(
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

    // Downsample curve to <= 120 points for crisp SVG rendering
    let equity_curve = if curve.len() > 120 {
        let step = (curve.len() as f64 / 120.0).ceil() as usize;
        let mut ds: Vec<(i64, f64)> = curve.iter().step_by(step.max(1)).copied().collect();
        if let Some(&last_pt) = curve.last() {
            if ds.last().map(|p| p.0) != Some(last_pt.0) {
                ds.push(last_pt);
            }
        }
        ds
    } else {
        curve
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
    }
}
