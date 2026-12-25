use crate::precision::{floor_to_step, quantize_hl_price, round_to_step, round_to_tick};
use crate::types::{
    DesiredOrder, ExchangeOrder, GridConfig, GridDirection, GridPreview, GridSpacing,
    InstrumentSpec, LotEntry, MarketBbo, OrderPolicy, Side, StopMode,
};

/// Build strictly increasing quantized price ladder of length `grid_count + 1`.
pub fn build_ladder(
    lower: f64,
    upper: f64,
    grid_count: usize,
    spacing: GridSpacing,
    spec: &InstrumentSpec,
) -> Result<Vec<f64>, String> {
    if grid_count < 2 || grid_count > 500 {
        return Err("grid_count must be between 2 and 500".into());
    }
    if !(lower > 0.0 && upper > lower && lower.is_finite() && upper.is_finite()) {
        return Err("invalid lower/upper price bounds".into());
    }

    let mut levels = Vec::with_capacity(grid_count + 1);
    let ratio = (upper / lower).powf(1.0 / grid_count as f64);
    let step = (upper - lower) / grid_count as f64;

    for i in 0..=grid_count {
        let raw = match spacing {
            GridSpacing::Arithmetic => {
                if i == 0 {
                    lower
                } else if i == grid_count {
                    upper
                } else {
                    lower + step * (i as f64)
                }
            }
            GridSpacing::Geometric => {
                if i == 0 {
                    lower
                } else if i == grid_count {
                    upper
                } else {
                    lower * ratio.powi(i as i32)
                }
            }
        };
        let q = if spec.venue.is_hyperliquid() {
            quantize_hl_price(raw, spec.size_decimals)
        } else {
            round_to_tick(raw, spec.tick_size)
        };
        if let Some(&prev) = levels.last() {
            if q <= prev {
                return Err(format!(
                    "grid spacing too tight for tick size {}: level {} ({}) <= level {} ({})",
                    spec.tick_size,
                    i,
                    q,
                    i - 1,
                    prev
                ));
            }
        }
        levels.push(q);
    }
    Ok(levels)
}

/// Preview and size a grid with explicit safety margin buffer (default 12% headroom)
/// so fees/funding/micro-dips never cause budget self-freeze loops.
pub fn preview_grid(
    cfg: &GridConfig,
    spec: &InstrumentSpec,
    mark_price: f64,
    existing_pos_qty: f64,
) -> GridPreview {
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    if cfg.leverage == 0 || cfg.leverage > spec.max_leverage.max(1) {
        errors.push(format!(
            "leverage {} out of venue bounds [1, {}]",
            cfg.leverage, spec.max_leverage
        ));
    }
    if cfg.total_margin_usd <= 0.0 || !cfg.total_margin_usd.is_finite() {
        errors.push("total_margin_usd must be positive".into());
    }
    if !(0.0..50.0).contains(&cfg.margin_buffer_pct) {
        errors.push("margin_buffer_pct must be in [0, 50)".into());
    }
    if cfg.stop_mode == StopMode::NativeStop && !cfg.venue.supports_native_stop() {
        errors.push(format!(
            "venue {} does not support native_stop; use soft_stop or none",
            cfg.venue
        ));
    }
    if cfg.stop_mode != StopMode::None {
        match cfg.direction {
            GridDirection::Long => {
                if let Some(sl) = cfg.stop_lower_price {
                    if sl >= cfg.lower_price || sl <= 0.0 {
                        errors.push("long stop_lower_price must be > 0 and < lower_price".into());
                    }
                } else {
                    errors.push("stop_lower_price is required for long grid with stop enabled".into());
                }
            }
            GridDirection::Short => {
                if let Some(su) = cfg.stop_upper_price {
                    if su <= cfg.upper_price {
                        errors.push("short stop_upper_price must be > upper_price".into());
                    }
                } else {
                    errors.push("stop_upper_price is required for short grid with stop enabled".into());
                }
            }
            GridDirection::Neutral => {
                if cfg.stop_lower_price.is_none() && cfg.stop_upper_price.is_none() {
                    errors.push("neutral stop requires stop_lower_price and/or stop_upper_price".into());
                }
            }
        }
    }

    let levels = match build_ladder(
        cfg.lower_price,
        cfg.upper_price,
        cfg.grid_count,
        cfg.spacing,
        spec,
    ) {
        Ok(l) => l,
        Err(e) => {
            errors.push(e);
            return GridPreview {
                valid: false,
                errors,
                warnings,
                levels: vec![],
                qty_per_grid: 0.0,
                max_position_qty: 0.0,
                max_notional_usd: 0.0,
                required_initial_margin_usd: 0.0,
                adverse_drawdown_usd: 0.0,
                effective_margin_budget_usd: 0.0,
                est_liquidation_price: None,
                est_liq_distance_pct: None,
                profit_per_grid_gross_pct: 0.0,
                profit_per_grid_net_pct: 0.0,
                reference_price: mark_price,
                live_funding_apr_pct: None,
                est_daily_funding_usd: None,
                portfolio_twe_after: None,
            };
        }
    };

    let ref_px = if mark_price > 0.0 {
        mark_price
    } else {
        (cfg.lower_price + cfg.upper_price) * 0.5
    };
    let n = cfg.grid_count as f64;
    let lev = cfg.leverage.max(1) as f64;
    let avg_px = levels.iter().sum::<f64>() / (levels.len() as f64);

    // Worst-case stress price for adverse drawdown envelope
    let stress_price = match cfg.direction {
        GridDirection::Long => cfg
            .stop_lower_price
            .unwrap_or(cfg.lower_price * 0.90),
        GridDirection::Short => cfg
            .stop_upper_price
            .unwrap_or(cfg.upper_price * 1.10),
        GridDirection::Neutral => {
            // Neutral worst-case either direction
            let down_dist = (avg_px - cfg.stop_lower_price.unwrap_or(cfg.lower_price * 0.90)).abs();
            let up_dist = (cfg.stop_upper_price.unwrap_or(cfg.upper_price * 1.10) - avg_px).abs();
            avg_px - down_dist.max(up_dist)
        }
    };

    // Per-unit (1 qty_per_grid across N intervals) worst-case margin + drawdown
    let per_unit_notional: f64 = match cfg.direction {
        GridDirection::Long => levels[..cfg.grid_count].iter().sum(),
        GridDirection::Short => levels[1..].iter().sum(),
        GridDirection::Neutral => levels[..cfg.grid_count].iter().sum::<f64>() * 0.65,
    };
    let per_unit_im = per_unit_notional / lev;
    let per_unit_adverse: f64 = match cfg.direction {
        GridDirection::Long => levels[..cfg.grid_count]
            .iter()
            .map(|&p| (p - stress_price).max(0.0))
            .sum(),
        GridDirection::Short => levels[1..]
            .iter()
            .map(|&p| (stress_price - p).max(0.0))
            .sum(),
        GridDirection::Neutral => (avg_px - stress_price).abs() * (n * 0.5),
    };
    let per_unit_total_req = per_unit_im + per_unit_adverse;
    let usable_budget = cfg.total_margin_usd * (1.0 - cfg.margin_buffer_pct / 100.0);

    let qty_per_grid = if let Some(explicit) = cfg.qty_per_grid {
        floor_to_step(explicit, spec.qty_step)
    } else if per_unit_total_req > 0.0 {
        floor_to_step(usable_budget / per_unit_total_req, spec.qty_step)
    } else {
        0.0
    };

    let min_level_px = levels[0];
    if qty_per_grid < spec.min_qty {
        errors.push(format!(
            "computed qty_per_grid ({qty_per_grid}) < venue min_qty ({}) — increase total_margin_usd or reduce grid_count",
            spec.min_qty
        ));
    }
    if qty_per_grid * min_level_px < spec.min_notional {
        errors.push(format!(
            "order notional at lower bound ({:.2} USD) < venue min_notional ({:.2} USD)",
            qty_per_grid * min_level_px,
            spec.min_notional
        ));
    }

    let max_pos = round_to_step(qty_per_grid * n, spec.qty_step);
    let max_notional = qty_per_grid * per_unit_notional;
    let req_im = qty_per_grid * per_unit_im;
    let adverse_dd = qty_per_grid * per_unit_adverse;
    let total_req = req_im + adverse_dd;

    if total_req > cfg.total_margin_usd * 1.001 {
        errors.push(format!(
            "explicit qty_per_grid requires {:.2} USD (IM {:.2} + adverse {:.2}) > total_margin_usd {:.2}",
            total_req, req_im, adverse_dd, cfg.total_margin_usd
        ));
    } else if total_req > usable_budget * 1.001 {
        warnings.push(format!(
            "margin headroom tighter than {:.1}% buffer ({:.2} / {:.2} USD)",
            cfg.margin_buffer_pct, total_req, cfg.total_margin_usd
        ));
    }

    // Approximate full-inventory liquidation price (assuming ~3% maintenance margin rate conservative)
    let mmr = 0.03;
    let est_liq = if max_pos > 0.0 {
        match cfg.direction {
            GridDirection::Long => {
                // Full long acquired at avg_entry = mean(levels[0..N]):
                let avg_entry = per_unit_notional / n;
                // Equity hits MM when: total_margin - max_pos * (avg_entry - liq) = max_pos * liq * mmr
                let liq = (avg_entry - cfg.total_margin_usd / max_pos) / (1.0 - mmr);
                Some(liq.max(0.0))
            }
            GridDirection::Short => {
                let avg_entry = per_unit_notional / n;
                let liq = (avg_entry + cfg.total_margin_usd / max_pos) / (1.0 + mmr);
                Some(liq)
            }
            GridDirection::Neutral => None,
        }
    } else {
        None
    };

    let est_liq_dist_pct = est_liq.map(|liq| ((ref_px - liq).abs() / ref_px) * 100.0);

    if let Some(d) = est_liq_dist_pct {
        if d < cfg.min_liq_distance_pct {
            warnings.push(format!(
                "full-fill est. liquidation distance ({:.1}%) is below guard threshold ({:.1}%)",
                d, cfg.min_liq_distance_pct
            ));
        }
    }

    if ref_px < cfg.lower_price || ref_px > cfg.upper_price {
        warnings.push(format!(
            "current mark ({:.4}) is outside [{:.4}, {:.4}] — grid will start in HOLDING_ONLY until price enters range",
            ref_px, cfg.lower_price, cfg.upper_price
        ));
    }
    if cfg.adopt_existing_position && existing_pos_qty.abs() > spec.qty_step {
        warnings.push(format!(
            "will adopt existing position of {:.6} {} seamlessly",
            existing_pos_qty, spec.base_asset
        ));
    }

    // Per-grid profit % (using narrowest grid interval at upper end for arithmetic)
    let min_step_pct = match cfg.spacing {
        GridSpacing::Arithmetic => {
            let d = (cfg.upper_price - cfg.lower_price) / n;
            (d / cfg.upper_price) * 100.0
        }
        GridSpacing::Geometric => ((cfg.upper_price / cfg.lower_price).powf(1.0 / n) - 1.0) * 100.0,
    };
    let roundtrip_fee_pct = (2.0 * spec.maker_fee_bps) / 100.0;
    let net_pct = min_step_pct - roundtrip_fee_pct;
    if net_pct <= 0.0 {
        warnings.push(format!(
            "grid step ({:.3}%) <= 2x maker fee ({:.3}%) — consider wider spacing or 0-fee venue (Lighter)",
            min_step_pct, roundtrip_fee_pct
        ));
    }

    GridPreview {
        valid: errors.is_empty(),
        errors,
        warnings,
        levels,
        qty_per_grid,
        max_position_qty: max_pos,
        max_notional_usd: max_notional,
        required_initial_margin_usd: req_im,
        adverse_drawdown_usd: adverse_dd,
        effective_margin_budget_usd: usable_budget,
        est_liquidation_price: est_liq,
        est_liq_distance_pct: est_liq_dist_pct,
        profit_per_grid_gross_pct: min_step_pct,
        profit_per_grid_net_pct: net_pct,
        reference_price: ref_px,
        live_funding_apr_pct: None,
        est_daily_funding_usd: None,
        portfolio_twe_after: None,
    }
}

/// Core stateless-convergent desired-order generator!
///
/// Given ONLY:
///   - grid config & quantized price ladder `levels[0..=N]`
///   - live `bbo` (bid/ask/mark)
///   - live `exchange_pos` (signed base qty from exchange truth)
///   - `allow_entries` (`true` in RUNNING, `false` in HOLDING_ONLY)
///
/// Returns the exact deterministic set of orders that SHOULD be resting on the book.
/// Zero dependence on historical fill/funding replay!
pub fn compute_desired_orders(
    cfg: &GridConfig,
    levels: &[f64],
    qty_per_grid: f64,
    spec: &InstrumentSpec,
    bbo: MarketBbo,
    exchange_pos: f64,
    allow_entries: bool,
) -> Vec<DesiredOrder> {
    if levels.len() < 3 || qty_per_grid <= 0.0 || !bbo.is_valid() {
        return Vec::new();
    }
    let pivot = nearest_level_index(levels, bbo.reference_price());
    compute_desired_orders_at_pivot(
        cfg,
        levels,
        qty_per_grid,
        spec,
        bbo,
        exchange_pos,
        allow_entries,
        pivot,
    )
}

/// Hysteresis sticky-anchor resolver: prevents midpoint pivot drift from prematurely cancelling
/// an unfilled TP order (e.g., bought 4400, resting TP at 4500, price rebounds to 4460 -> MUST keep
/// pivot at 4400 until 4500 actually fills or is strictly cleared!), while remaining 100% restart-safe.
pub fn resolve_sticky_pivot(
    levels: &[f64],
    bbo: MarketBbo,
    open_orders: &[ExchangeOrder],
    tick_size: f64,
    prev_anchor: Option<usize>,
) -> usize {
    if levels.is_empty() {
        return 0;
    }
    let last_idx = levels.len() - 1;
    let ref_px = bbo.reference_price();
    let matches_lvl = |px: f64, target: f64| -> bool {
        let tol = (tick_size * 1.5).max(target * 0.0005);
        (px - target).abs() <= tol
    };
    let has_resting = |side: Side, lvl_px: f64| -> bool {
        open_orders
            .iter()
            .any(|o| !o.is_stop && o.side == side && matches_lvl(o.price, lvl_px))
    };

    // 1. Initialize anchor (prefer inferring exact bracket from resting exchange orders on restart!)
    let mut p = match prev_anchor {
        Some(idx) => idx.min(last_idx),
        None => {
            let mut highest_buy: Option<usize> = None;
            let mut lowest_sell: Option<usize> = None;
            for o in open_orders.iter().filter(|o| !o.is_stop) {
                let idx = nearest_level_index(levels, o.price);
                if !matches_lvl(o.price, levels[idx]) {
                    continue;
                }
                match o.side {
                    Side::Buy if levels[idx] <= ref_px + tick_size => {
                        highest_buy = Some(highest_buy.map_or(idx, |cur| cur.max(idx)));
                    }
                    Side::Sell if levels[idx] >= ref_px - tick_size => {
                        lowest_sell = Some(lowest_sell.map_or(idx, |cur| cur.min(idx)));
                    }
                    _ => {}
                }
            }
            match (highest_buy, lowest_sell) {
                (Some(b), Some(s)) if b + 1 < s => b + 1,
                (None, Some(s)) if s > 0 && ref_px >= levels[0] && ref_px < levels[s] => s - 1,
                (Some(b), None)
                    if b < last_idx
                        && ref_px > levels[b]
                        && (b + 2 > last_idx || ref_px < levels[b + 2]) =>
                {
                    b + 1
                }
                _ => nearest_level_index(levels, ref_px),
            }
        }
    };

    // 2. Advance anchor UP only on FULL level crossing (never midpoint!) and never leapfrog an unfilled resting sell
    while p < last_idx && ref_px >= levels[p + 1] {
        let sell_waiting = has_resting(Side::Sell, levels[p + 1]);
        if sell_waiting && (bbo.bid <= 0.0 || bbo.bid <= levels[p + 1] + tick_size) {
            break;
        }
        p += 1;
    }

    // 3. Step anchor DOWN only on FULL level crossing (never midpoint!) and never leapfrog an unfilled resting buy
    while p > 0 && ref_px <= levels[p - 1] {
        let buy_waiting = has_resting(Side::Buy, levels[p - 1]);
        if buy_waiting && (bbo.ask <= 0.0 || bbo.ask >= levels[p - 1] - tick_size) {
            break;
        }
        p -= 1;
    }

    p
}

pub fn compute_desired_orders_at_pivot(
    cfg: &GridConfig,
    levels: &[f64],
    qty_per_grid: f64,
    spec: &InstrumentSpec,
    bbo: MarketBbo,
    exchange_pos: f64,
    allow_entries: bool,
    pivot: usize,
) -> Vec<DesiredOrder> {
    if levels.len() < 3 || qty_per_grid <= 0.0 || !bbo.is_valid() {
        return Vec::new();
    }
    let n = levels.len() - 1; // number of grid intervals
    let pivot = pivot.min(n);
    let ref_px = bbo.reference_price();
    let dust_eps = (spec.qty_step * 1.05).max(1e-12);
    let mut desired = Vec::with_capacity(n);

    match cfg.direction {
        GridDirection::Long => {
            let pos = exchange_pos.max(0.0);
            // 1. Allocate reduce-only TP sells for ALL held long inventory (even in HOLDING_ONLY!)
            if pos > dust_eps {
                let first_sell = if ref_px < levels[0] {
                    // Below lower bound (e.g. HYPE=69 on 73..82 grid): TP sells start at levels[1] (73.45)!
                    1
                } else {
                    (pivot + 1).min(n)
                };
                let avail_levels = n + 1 - first_sell;
                let chunks = split_inventory_dust_free(
                    pos,
                    qty_per_grid,
                    avail_levels,
                    spec,
                    levels[first_sell],
                );
                for (offset, qty) in chunks.into_iter().enumerate() {
                    let lvl = (first_sell + offset).min(n);
                    let px = levels[lvl];
                    let suppressed = cfg.policy == OrderPolicy::PostOnly
                        && bbo.bid > 0.0
                        && px <= bbo.bid;
                    desired.push(DesiredOrder {
                        level_index: lvl,
                        side: Side::Sell,
                        price: px,
                        qty,
                        reduce_only: true,
                        suppressed_by_bbo: suppressed,
                    });
                }
            }

            // 2. Allocate entry buys below pivot when entries are allowed & price is within bounds
            if allow_entries {
                let max_pos = qty_per_grid * (n as f64);
                let fill_ratio = if max_pos > 1e-12 {
                    (pos / max_pos).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let mut remaining_cap = (max_pos - pos).max(0.0);
                // Iterate from nearest below pivot downwards so closest buys get priority
                let mut start_buy = if ref_px > levels[n] {
                    // Above upper bound: highest buy level is n-1 (leaving top exit line n)
                    n.saturating_sub(1)
                } else if pivot == 0 {
                    // At or below bottom line: only place level 0 if ref_px > levels[0]
                    if ref_px > levels[0] {
                        0
                    } else {
                        usize::MAX
                    }
                } else {
                    pivot - 1
                };
                // #5 Inventory Skew: when heavily loaded (>=65% of max pos), skip nearest entry rung to widen adverse spacing
                if cfg.inventory_skew_enabled && fill_ratio >= 0.65 && start_buy != usize::MAX {
                    start_buy = if start_buy > 0 { start_buy - 1 } else { usize::MAX };
                }

                if start_buy != usize::MAX {
                    for lvl in (0..=start_buy).rev() {
                        let px = levels[lvl];
                        let order_qty = skewed_entry_qty(qty_per_grid, fill_ratio, cfg, spec, px);
                        if remaining_cap + dust_eps < order_qty {
                            break;
                        }
                        if px >= ref_px && lvl >= pivot {
                            continue;
                        }
                        if order_qty < spec.min_qty || order_qty * px < spec.min_notional {
                            continue;
                        }
                        let suppressed = cfg.policy == OrderPolicy::PostOnly
                            && bbo.ask > 0.0
                            && px >= bbo.ask;
                        desired.push(DesiredOrder {
                            level_index: lvl,
                            side: Side::Buy,
                            price: px,
                            qty: order_qty,
                            reduce_only: false,
                            suppressed_by_bbo: suppressed,
                        });
                        remaining_cap -= order_qty;
                    }
                }
            }
        }
        GridDirection::Short => {
            let pos = (-exchange_pos).max(0.0);
            // 1. Allocate reduce-only TP buys for ALL held short inventory
            if pos > dust_eps {
                let first_buy = if ref_px > levels[n] {
                    n - 1
                } else {
                    pivot.saturating_sub(1)
                };
                let avail_levels = first_buy + 1;
                let chunks = split_inventory_dust_free(
                    pos,
                    qty_per_grid,
                    avail_levels,
                    spec,
                    levels[first_buy],
                );
                for (offset, qty) in chunks.into_iter().enumerate() {
                    let lvl = first_buy.saturating_sub(offset);
                    let px = levels[lvl];
                    let suppressed = cfg.policy == OrderPolicy::PostOnly
                        && bbo.ask > 0.0
                        && px >= bbo.ask;
                    desired.push(DesiredOrder {
                        level_index: lvl,
                        side: Side::Buy,
                        price: px,
                        qty,
                        reduce_only: true,
                        suppressed_by_bbo: suppressed,
                    });
                }
            }

            // 2. Allocate entry sells above pivot when allowed
            if allow_entries {
                let max_pos = qty_per_grid * (n as f64);
                let fill_ratio = if max_pos > 1e-12 {
                    (pos / max_pos).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let mut remaining_cap = (max_pos - pos).max(0.0);
                let mut start_sell = if ref_px < levels[0] {
                    1
                } else if pivot >= n {
                    if ref_px < levels[n] {
                        n
                    } else {
                        usize::MAX
                    }
                } else {
                    pivot + 1
                };
                if cfg.inventory_skew_enabled && fill_ratio >= 0.65 && start_sell != usize::MAX {
                    start_sell = if start_sell < n { start_sell + 1 } else { usize::MAX };
                }
                if start_sell != usize::MAX {
                    for lvl in start_sell..=n {
                        let px = levels[lvl];
                        let order_qty = skewed_entry_qty(qty_per_grid, fill_ratio, cfg, spec, px);
                        if remaining_cap + dust_eps < order_qty {
                            break;
                        }
                        if order_qty < spec.min_qty || order_qty * px < spec.min_notional {
                            continue;
                        }
                        let suppressed = cfg.policy == OrderPolicy::PostOnly
                            && bbo.bid > 0.0
                            && px <= bbo.bid;
                        desired.push(DesiredOrder {
                            level_index: lvl,
                            side: Side::Sell,
                            price: px,
                            qty: order_qty,
                            reduce_only: false,
                            suppressed_by_bbo: suppressed,
                        });
                        remaining_cap -= order_qty;
                    }
                }
            }
        }
        GridDirection::Neutral => {
            let max_abs_pos = qty_per_grid * (n as f64) * 0.65;
            // Buys below pivot (reducing short or opening long)
            let can_buy_more = allow_entries || exchange_pos < -dust_eps;
            if can_buy_more && pivot > 0 {
                let mut cap = if allow_entries {
                    (max_abs_pos - exchange_pos).max(0.0)
                } else {
                    (-exchange_pos).max(0.0)
                };
                for lvl in (0..pivot).rev() {
                    if cap + dust_eps < qty_per_grid {
                        break;
                    }
                    let px = levels[lvl];
                    let reduce_only = !allow_entries;
                    let suppressed = cfg.policy == OrderPolicy::PostOnly
                        && bbo.ask > 0.0
                        && px >= bbo.ask;
                    desired.push(DesiredOrder {
                        level_index: lvl,
                        side: Side::Buy,
                        price: px,
                        qty: qty_per_grid,
                        reduce_only,
                        suppressed_by_bbo: suppressed,
                    });
                    cap -= qty_per_grid;
                }
            }
            // Sells above pivot (reducing long or opening short)
            let can_sell_more = allow_entries || exchange_pos > dust_eps;
            if can_sell_more && pivot < n {
                let mut cap = if allow_entries {
                    (max_abs_pos + exchange_pos).max(0.0)
                } else {
                    exchange_pos.max(0.0)
                };
                for lvl in (pivot + 1)..=n {
                    if cap + dust_eps < qty_per_grid {
                        break;
                    }
                    let px = levels[lvl];
                    let reduce_only = !allow_entries;
                    let suppressed = cfg.policy == OrderPolicy::PostOnly
                        && bbo.bid > 0.0
                        && px <= bbo.bid;
                    desired.push(DesiredOrder {
                        level_index: lvl,
                        side: Side::Sell,
                        price: px,
                        qty: qty_per_grid,
                        reduce_only,
                        suppressed_by_bbo: suppressed,
                    });
                    cap -= qty_per_grid;
                }
            }
        }
    }

    // Apply optional active-order window per side (keeps nearest K orders to market)
    if let Some(max_per_side) = cfg.max_active_orders_per_side {
        if max_per_side > 0 {
            let mut buys: Vec<DesiredOrder> = desired
                .iter()
                .filter(|d| d.side == Side::Buy)
                .cloned()
                .collect();
            let mut sells: Vec<DesiredOrder> = desired
                .iter()
                .filter(|d| d.side == Side::Sell)
                .cloned()
                .collect();
            buys.sort_by(|a, b| b.price.total_cmp(&a.price)); // closest (highest) first
            sells.sort_by(|a, b| a.price.total_cmp(&b.price)); // closest (lowest) first
            buys.truncate(max_per_side);
            sells.truncate(max_per_side);
            desired = buys;
            desired.extend(sells);
        }
    }

    // Sort closest to market first so urgent orders are placed first
    desired.sort_by(|a, b| {
        (a.price - ref_px)
            .abs()
            .total_cmp(&(b.price - ref_px).abs())
    });
    desired
}

/// #5 Inventory Skew: smoothly scales down adverse entry quantity as inventory utilization rises.
fn skewed_entry_qty(
    base_qty: f64,
    fill_ratio: f64,
    cfg: &GridConfig,
    spec: &InstrumentSpec,
    px: f64,
) -> f64 {
    if !cfg.inventory_skew_enabled || fill_ratio <= 0.05 {
        return base_qty;
    }
    let f = cfg.inventory_skew_factor.clamp(0.0, 0.8);
    let mult = (1.0 - f * fill_ratio.clamp(0.0, 1.0)).max(0.25);
    let q = floor_to_step(base_qty * mult, spec.qty_step);
    if q < spec.min_qty || q * px < spec.min_notional {
        base_qty
    } else {
        q
    }
}

/// #7 Exact FIFO lot accounting for accurate realized PnL across arithmetic, geometric, and skewed fills.
/// `LotEntry.qty` is signed (`> 0` for long lots, `< 0` for short lots).
/// Returns `(realized_pnl_usd, closed_qty_abs)`.
pub fn apply_fill_fifo(
    open_lots: &mut Vec<LotEntry>,
    fill_side: Side,
    fill_price: f64,
    fill_qty: f64,
    _direction: GridDirection,
) -> (f64, f64) {
    if fill_qty <= 1e-12 || fill_price <= 0.0 {
        return (0.0, 0.0);
    }
    let mut delta = match fill_side {
        Side::Buy => fill_qty,
        Side::Sell => -fill_qty,
    };
    let mut realized = 0.0;
    let mut closed = 0.0;

    while delta.abs() > 1e-12 {
        let Some(front) = open_lots.first_mut() else {
            break;
        };
        if front.qty * delta >= 0.0 {
            // Same direction -> adds to position instead of closing
            break;
        }
        let matched = front.qty.abs().min(delta.abs());
        if front.qty > 0.0 {
            // Closing a long lot via sell
            realized += (fill_price - front.price) * matched;
            front.qty -= matched;
            delta += matched;
        } else {
            // Closing a short lot via buy
            realized += (front.price - fill_price) * matched;
            front.qty += matched;
            delta -= matched;
        }
        closed += matched;
        if front.qty.abs() <= 1e-12 {
            open_lots.remove(0);
        }
    }

    if delta.abs() > 1e-12 {
        open_lots.push(LotEntry {
            price: fill_price,
            qty: delta,
        });
    }
    (realized, closed)
}

/// Exact LIFO (adjacent-grid pairing) lot accounting for perpetual grid trading.
/// Matches each closing fill against the most recent opposite-side open lot (`open_lots.last_mut()`),
/// so every buy-low / sell-high grid bounce realizes its true positive grid spread profit instead of
/// pairing against an old higher-priced top-of-range inventory lot (as FIFO does during drawdowns).
///
/// Exact conservation identity for any sequence of fills:
/// `sum(realized_pnl) + lots_unrealized_pnl(open_lots, mark_px) == cashflow + net_qty * mark_px`.
/// Returns `(realized_pnl_usd, closed_qty_abs)`.
pub fn apply_fill_lifo(
    open_lots: &mut Vec<LotEntry>,
    fill_side: Side,
    fill_price: f64,
    fill_qty: f64,
    _direction: GridDirection,
) -> (f64, f64) {
    if fill_qty <= 1e-12 || fill_price <= 0.0 {
        return (0.0, 0.0);
    }
    let mut delta = match fill_side {
        Side::Buy => fill_qty,
        Side::Sell => -fill_qty,
    };
    let mut realized = 0.0;
    let mut closed = 0.0;

    while delta.abs() > 1e-12 {
        let Some(back) = open_lots.last_mut() else {
            break;
        };
        if back.qty * delta >= 0.0 {
            break;
        }
        let matched = back.qty.abs().min(delta.abs());
        if back.qty > 0.0 {
            // Closing a long lot via sell
            realized += (fill_price - back.price) * matched;
            back.qty -= matched;
            delta += matched;
        } else {
            // Closing a short lot via buy
            realized += (back.price - fill_price) * matched;
            back.qty += matched;
            delta -= matched;
        }
        closed += matched;
        if back.qty.abs() <= 1e-12 {
            open_lots.pop();
        }
    }

    if delta.abs() > 1e-12 {
        open_lots.push(LotEntry {
            price: fill_price,
            qty: delta,
        });
    }
    (realized, closed)
}

/// Mark-to-market unrealized PnL of remaining `open_lots` at `mark_px`.
/// Guarantees `realized_pnl_usd + lots_unrealized_pnl(open_lots, mark_px)` equals exact cashflow+MTM
/// without FIFO/average-cost mismatch!
pub fn lots_unrealized_pnl(open_lots: &[LotEntry], mark_px: f64) -> f64 {
    if mark_px <= 0.0 || !mark_px.is_finite() {
        return 0.0;
    }
    open_lots
        .iter()
        .map(|lot| {
            if lot.qty > 0.0 {
                (mark_px - lot.price) * lot.qty
            } else {
                (lot.price - mark_px) * (-lot.qty)
            }
        })
        .sum()
}

/// Classifies whether a closing fill is a non-grid exit (stop-loss, manual flatten, auto-unstuck)
/// rather than a normal passive grid pairing cycle.
pub fn is_non_grid_close_fill(
    is_maker: bool,
    fill_qty: f64,
    unit_qty: f64,
    client_order_id: Option<&str>,
) -> bool {
    if let Some(cid) = client_order_id {
        let low = cid.to_ascii_lowercase();
        if low.contains("stop") || low.contains("close") || low.contains("unstuck") {
            return true;
        }
    }
    if !is_maker {
        return true;
    }
    unit_qty > 1e-12 && fill_qty > unit_qty * 2.5
}

/// Split an exchange position `pos` into `<= max_slots` TP chunks of size `unit`,
/// automatically absorbing sub-step / sub-min-notional dust into the last chunk
/// so dust (`1e-8` or `< $10` residual) can NEVER strand or fail validation!
fn split_inventory_dust_free(
    pos: f64,
    unit: f64,
    max_slots: usize,
    spec: &InstrumentSpec,
    ref_exit_px: f64,
) -> Vec<f64> {
    if pos <= 0.0 || unit <= 0.0 || max_slots == 0 {
        return Vec::new();
    }
    let clean_pos = floor_to_step(pos, spec.qty_step);
    if clean_pos < spec.min_qty || clean_pos * ref_exit_px < spec.min_notional {
        return Vec::new();
    }

    let dust_notional = spec.min_notional * 1.15;
    let raw_full = (clean_pos / unit).floor() as usize;
    let mut chunks = Vec::new();

    if raw_full == 0 {
        // Position smaller than 1 unit, but meets min_qty & min_notional -> single clean exit
        chunks.push(clean_pos);
        return chunks;
    }

    let slots = raw_full.min(max_slots);
    let mut assigned = 0.0;
    for _ in 0..slots {
        chunks.push(unit);
        assigned += unit;
    }
    let rem = floor_to_step((clean_pos - assigned).max(0.0), spec.qty_step);
    if rem > 0.0 {
        let rem_is_tradeable = rem >= spec.min_qty && rem * ref_exit_px >= dust_notional;
        if rem_is_tradeable && chunks.len() < max_slots {
            chunks.push(rem);
        } else if let Some(last) = chunks.last_mut() {
            // Merge dust or overflow cleanly into the outermost TP slot so 100% of position is covered
            *last = round_to_step(*last + rem, spec.qty_step);
        }
    }
    chunks
}

pub fn nearest_level_index(levels: &[f64], price: f64) -> usize {
    let mut best_idx = 0;
    let mut best_dist = f64::INFINITY;
    for (i, &lvl) in levels.iter().enumerate() {
        let d = (lvl - price).abs();
        if d < best_dist {
            best_dist = d;
            best_idx = i;
        }
    }
    best_idx
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DriftPolicy, OutOfRangeMode, VenueId};

    fn hype_spec() -> InstrumentSpec {
        InstrumentSpec {
            venue: VenueId::Bulk,
            symbol: "HYPE-USD".into(),
            base_asset: "HYPE".into(),
            quote_asset: "USD".into(),
            tick_size: 0.01,
            qty_step: 1e-8,
            price_decimals: 2,
            size_decimals: 8,
            min_qty: 0.001,
            min_notional: 10.0,
            max_leverage: 20,
            maker_fee_bps: 0.0,
            taker_fee_bps: 2.5,
            market_id: 1,
        }
    }

    fn hype_grid_cfg() -> GridConfig {
        GridConfig {
            id: "g-test1234".into(),
            name: "HYPE Long".into(),
            venue: VenueId::Bulk,
            symbol: "HYPE-USD".into(),
            direction: GridDirection::Long,
            spacing: GridSpacing::Arithmetic,
            lower_price: 73.0,
            upper_price: 82.0,
            grid_count: 20,
            total_margin_usd: 450.0,
            margin_buffer_pct: 12.0,
            leverage: 10,
            qty_per_grid: Some(1.01536243),
            policy: OrderPolicy::PostOnly,
            stop_mode: StopMode::None,
            stop_lower_price: None,
            stop_upper_price: None,
            soft_stop_confirm_secs: 10,
            out_of_range: OutOfRangeMode::Hold,
            trailing_step_limit: None,
            min_free_margin_usd: 20.0,
            min_liq_distance_pct: 10.0,
            drift_policy: DriftPolicy::Adopt,
            adopt_existing_position: true,
            max_active_orders_per_side: None,
            ..GridConfig::default()
        }
    }

    #[test]
    fn test_bulk_hype_adoption_out_of_range_keeps_all_tp_sells() {
        // Exact real-world scenario of stuck Bulk grid g-295bfc0fe49a4ebc:
        // HYPE dipped to 69.05 (below 73 lower bound), holding 5.07681214 HYPE (5 lots + 1e-8 dust!).
        let spec = hype_spec();
        let cfg = hype_grid_cfg();
        let levels = build_ladder(73.0, 82.0, 20, GridSpacing::Arithmetic, &spec).unwrap();
        assert_eq!(levels.len(), 21);
        assert_eq!(levels[0], 73.0);
        assert_eq!(levels[1], 73.45);
        assert_eq!(levels[20], 82.0);

        let bbo = MarketBbo {
            bid: 69.04,
            ask: 69.06,
            mark: 69.05,
            ts_ms: 1,
        };
        // In HOLDING_ONLY (allow_entries=false), ZERO buys placed, ALL 5.07681214 HYPE covered by 5 TP sells!
        let orders = compute_desired_orders(
            &cfg,
            &levels,
            1.01536243,
            &spec,
            bbo,
            5.07681214, // 5 * 1.01536243 - 1e-8!
            false,
        );
        assert!(orders.iter().all(|o| o.side == Side::Sell && o.reduce_only));
        assert_eq!(orders.len(), 5);
        let total_sell: f64 = orders.iter().map(|o| o.qty).sum();
        assert!((total_sell - 5.07681214).abs() < 1e-7);
        assert_eq!(orders[0].price, 73.45);
        assert_eq!(orders[4].price, 75.25);
    }

    #[test]
    fn test_in_range_pivot_refill_symmetry() {
        let spec = hype_spec();
        let cfg = hype_grid_cfg();
        let levels = build_ladder(73.0, 82.0, 20, GridSpacing::Arithmetic, &spec).unwrap();
        let q = 1.0;

        // Price at 75.25 (level 5), holding 5 units
        let bbo1 = MarketBbo { bid: 75.24, ask: 75.26, mark: 75.25, ts_ms: 1 };
        let o1 = compute_desired_orders(&cfg, &levels, q, &spec, bbo1, 5.0, true);
        let buys1: Vec<usize> = o1.iter().filter(|o| o.side == Side::Buy).map(|o| o.level_index).collect();
        let sells1: Vec<usize> = o1.iter().filter(|o| o.side == Side::Sell).map(|o| o.level_index).collect();
        assert_eq!(buys1.len(), 5); // levels 0..=4
        assert_eq!(sells1.len(), 5); // levels 6..=10
        assert!(buys1.contains(&4));
        assert!(sells1.contains(&6));
        assert!(!buys1.contains(&5) && !sells1.contains(&5)); // pivot 5 is empty

        // Price drops to 74.80 (level 4) and fills buy@4 -> pos=6.0 -> instant TP sell appears at level 5!
        let bbo2 = MarketBbo { bid: 74.79, ask: 74.81, mark: 74.80, ts_ms: 2 };
        let o2 = compute_desired_orders(&cfg, &levels, q, &spec, bbo2, 6.0, true);
        let sells2: Vec<usize> = o2.iter().filter(|o| o.side == Side::Sell).map(|o| o.level_index).collect();
        assert!(sells2.contains(&5));
        assert_eq!(sells2.len(), 6);
    }

    #[test]
    fn test_post_only_bbo_suppression_in_memory() {
        let spec = hype_spec();
        let cfg = hype_grid_cfg();
        let levels = build_ladder(73.0, 82.0, 20, GridSpacing::Arithmetic, &spec).unwrap();
        // Wide spread where best_ask dips below level 4 (74.80) while mark is 75.25
        let bbo = MarketBbo { bid: 74.70, ask: 74.75, mark: 75.25, ts_ms: 1 };
        let orders = compute_desired_orders(&cfg, &levels, 1.0, &spec, bbo, 2.0, true);
        let l4 = orders.iter().find(|o| o.level_index == 4 && o.side == Side::Buy).unwrap();
        assert!(l4.suppressed_by_bbo);
    }

    #[test]
    fn test_preview_enforces_margin_buffer() {
        let spec = hype_spec();
        let mut cfg = hype_grid_cfg();
        cfg.qty_per_grid = None;
        cfg.total_margin_usd = 400.0;
        cfg.margin_buffer_pct = 12.0;
        let p = preview_grid(&cfg, &spec, 75.0, 0.0);
        assert!(p.valid, "errors: {:?}", p.errors);
        assert!(p.required_initial_margin_usd + p.adverse_drawdown_usd <= 400.0 * 0.88 + 1e-6);
    }

    #[test]
    fn test_sticky_pivot_prevents_premature_tp_cancel_and_wash_rebuy() {
        let spec = hype_spec();
        let mut cfg = hype_grid_cfg();
        cfg.lower_price = 4000.0;
        cfg.upper_price = 5000.0;
        cfg.grid_count = 10; // 4000, 4100, ..., 4400(L4), 4500(L5), 4600(L6), ..., 5000(L10)
        cfg.qty_per_grid = Some(0.1);
        let levels = build_ladder(4000.0, 5000.0, 10, GridSpacing::Arithmetic, &spec).unwrap();

        let mk_ord = |side: Side, px: f64, ro: bool| ExchangeOrder {
            venue: VenueId::Bulk,
            symbol: "HYPE-USD".into(),
            order_id: format!("o-{px}"),
            client_order_id: None,
            side,
            price: px,
            qty: 0.1,
            filled_qty: 0.0,
            reduce_only: ro,
            is_stop: false,
            trigger_price: None,
            status: "resting".into(),
            ts_ms: 1,
        };

        // 1. Bought at 4400 (L4): anchor=4 -> TP sell rests at 4500 (L5), buy rests at 4300 (L3)
        let resting = vec![mk_ord(Side::Sell, 4500.0, true), mk_ord(Side::Buy, 4300.0, false)];

        // 2. Price rebounds past midpoint to 4460 (and 4495) BEFORE reaching 4500:
        //    anchor MUST stay 4 so 4500 TP sell is NEVER cancelled prematurely!
        let bbo_4460 = MarketBbo { bid: 4459.5, ask: 4460.5, mark: 4460.0, ts_ms: 2 };
        let p = resolve_sticky_pivot(&levels, bbo_4460, &resting, 0.01, Some(4));
        assert_eq!(p, 4);
        let desired = compute_desired_orders_at_pivot(&cfg, &levels, 0.1, &spec, bbo_4460, 0.1, true, p);
        assert!(desired.iter().any(|o| o.side == Side::Sell && (o.price - 4500.0).abs() < 1e-6));
        assert!(!desired.iter().any(|o| o.side == Side::Buy && (o.price - 4400.0).abs() < 1e-6));

        // 3. Even across a restart (prev_anchor=None) at mark=4470, resting 4300/4500 infers anchor=4!
        let bbo_4470 = MarketBbo { bid: 4469.5, ask: 4470.5, mark: 4470.0, ts_ms: 3 };
        assert_eq!(resolve_sticky_pivot(&levels, bbo_4470, &resting, 0.01, None), 4);

        // 4. 4500 TP sells & fills -> anchor snaps to 5 (4500). Price ticks to 4510:
        //    MUST NOT wash-rebuy at 4500 yet; highest buy is 4400!
        let bbo_4510 = MarketBbo { bid: 4509.5, ask: 4510.5, mark: 4510.0, ts_ms: 4 };
        let p_after = resolve_sticky_pivot(&levels, bbo_4510, &[mk_ord(Side::Buy, 4400.0, false)], 0.01, Some(5));
        assert_eq!(p_after, 5);
        let d_4510 = compute_desired_orders_at_pivot(&cfg, &levels, 0.1, &spec, bbo_4510, 0.0, true, p_after);
        assert!(!d_4510.iter().any(|o| o.side == Side::Buy && (o.price - 4500.0).abs() < 1e-6));
        assert!(d_4510.iter().any(|o| o.side == Side::Buy && (o.price - 4400.0).abs() < 1e-6));

        // 5. Price continues up and crosses full next level 4600 (4605, no resting sell at 4600):
        //    anchor advances to 6 -> NOW 4500 buy IS placed!
        let bbo_4605 = MarketBbo { bid: 4604.5, ask: 4605.5, mark: 4605.0, ts_ms: 5 };
        let p_4605 = resolve_sticky_pivot(&levels, bbo_4605, &[mk_ord(Side::Buy, 4400.0, false)], 0.01, Some(5));
        assert_eq!(p_4605, 6);
        let d_4605 = compute_desired_orders_at_pivot(&cfg, &levels, 0.1, &spec, bbo_4605, 0.0, true, p_4605);
        assert!(d_4605.iter().any(|o| o.side == Side::Buy && (o.price - 4500.0).abs() < 1e-6));
    }

    #[test]
    fn test_fifo_pnl_and_inventory_skew() {
        let mut lots = Vec::new();
        // Buy 0.5 @ 100, Buy 0.5 @ 90 -> Sell 0.75 @ 110 closes 0.5@100 (+5) and 0.25@90 (+5) = +10!
        let (r1, c1) = apply_fill_fifo(&mut lots, Side::Buy, 100.0, 0.5, GridDirection::Long);
        assert_eq!(r1, 0.0);
        assert_eq!(c1, 0.0);
        apply_fill_fifo(&mut lots, Side::Buy, 90.0, 0.5, GridDirection::Long);
        let (r2, c2) = apply_fill_fifo(&mut lots, Side::Sell, 110.0, 0.75, GridDirection::Long);
        assert!((r2 - 10.0).abs() < 1e-9);
        assert!((c2 - 0.75).abs() < 1e-9);
        assert_eq!(lots.len(), 1);
        assert!((lots[0].qty - 0.25).abs() < 1e-9);

        // Inventory skew: at 70% position loaded, entry qty shrinks and nearest buy rung is skipped
        let spec = hype_spec();
        let mut cfg = hype_grid_cfg();
        cfg.inventory_skew_enabled = true;
        cfg.inventory_skew_factor = 0.5;
        cfg.qty_per_grid = Some(2.0);
        let levels = build_ladder(73.0, 82.0, 20, GridSpacing::Arithmetic, &spec).unwrap();
        let bbo = MarketBbo { bid: 77.49, ask: 77.51, mark: 77.50, ts_ms: 1 }; // L10 = 77.50
        let orders = compute_desired_orders_at_pivot(&cfg, &levels, 2.0, &spec, bbo, 28.0, true, 10);
        let buys: Vec<&DesiredOrder> = orders.iter().filter(|o| o.side == Side::Buy).collect();
        // L9 should be skipped because fill_ratio = 28/40 = 0.70 >= 0.65!
        assert!(!buys.iter().any(|o| o.level_index == 9));
        // Skewed entry qty = 2.0 * (1 - 0.5 * 0.7) = 1.30 < 2.0
        assert!(buys[0].qty < 1.5 && buys[0].qty > 1.0);
    }

    #[test]
    fn test_lifo_grid_pairing_and_pnl_conservation_vs_zec_drawdown() {
        // ZEC drawdown bounce scenario: Buy @ 661.16, 652.49, 610.80 -> Sell @ 618.92!
        // FIFO mistakenly booked a -$0.84 loss; LIFO books the exact +$0.1624 grid profit
        // AND `realized + lots_unrealized_pnl == cashflow + net_qty * mark` holds to 1e-9!
        let mut lots = Vec::new();
        let mut realized = 0.0;
        let fills = [
            (Side::Buy, 661.16, 0.02),
            (Side::Buy, 652.49, 0.02),
            (Side::Buy, 610.80, 0.02),
            (Side::Sell, 618.92, 0.02),
        ];
        let mut cashflow = 0.0;
        let mut net_qty = 0.0;
        for (side, px, q) in fills {
            let (rpnl, _) = apply_fill_lifo(&mut lots, side, px, q, GridDirection::Long);
            realized += rpnl;
            match side {
                Side::Buy => {
                    cashflow -= px * q;
                    net_qty += q;
                }
                Side::Sell => {
                    cashflow += px * q;
                    net_qty -= q;
                }
            }
        }
        // Grid profit MUST be positive: (618.92 - 610.80) * 0.02 = +$0.1624
        assert!((realized - 0.1624).abs() < 1e-9, "got {realized}");
        let mark = 606.0;
        let upnl = lots_unrealized_pnl(&lots, mark);
        let ground_truth = cashflow + net_qty * mark;
        assert!(
            ((realized + upnl) - ground_truth).abs() < 1e-9,
            "conservation violated: {} vs {}",
            realized + upnl,
            ground_truth
        );

        // Non-grid close classification: Maker grid fill -> false; Taker or bulk stop-loss -> true
        assert!(!is_non_grid_close_fill(true, 0.000332, 0.000332, None));
        assert!(!is_non_grid_close_fill(true, 0.000405, 0.000332, None));
        assert!(is_non_grid_close_fill(false, 0.009732, 0.000332, None));
        assert!(is_non_grid_close_fill(true, 0.005, 0.000332, None));
        assert!(is_non_grid_close_fill(true, 0.02, 0.02, Some("grid-stop-1")));
    }
}
