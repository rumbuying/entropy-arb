use crate::precision::{quantize_hl_price, round_to_tick};
use crate::types::{GridConfig, GridSpacing, InstrumentSpec, OutOfRangeMode};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrailingShift {
    pub direction: i32, // +1 up, -1 down
    pub steps: u32,
    pub new_lower: f64,
    pub new_upper: f64,
    pub new_stop_lower: Option<f64>,
    pub new_stop_upper: Option<f64>,
}

/// Evaluates whether the grid range should dynamically trail upward or downward
/// when price breaks out of `[lower_price, upper_price]`.
pub fn evaluate_trailing_shift(
    cfg: &GridConfig,
    spec: &InstrumentSpec,
    mark_price: f64,
    shifts_done: u32,
) -> Option<TrailingShift> {
    if mark_price <= 0.0 || !mark_price.is_finite() {
        return None;
    }
    if let Some(limit) = cfg.trailing_step_limit {
        if shifts_done >= limit {
            return None;
        }
    }

    let allow_up = matches!(
        cfg.out_of_range,
        OutOfRangeMode::TrailingUp | OutOfRangeMode::TrailingBoth
    );
    let allow_down = matches!(
        cfg.out_of_range,
        OutOfRangeMode::TrailingDown | OutOfRangeMode::TrailingBoth
    );
    if !allow_up && !allow_down {
        return None;
    }

    let n = cfg.grid_count as f64;
    let quant = |p: f64| {
        if spec.venue.is_hyperliquid() {
            quantize_hl_price(p, spec.size_decimals)
        } else {
            round_to_tick(p, spec.tick_size)
        }
    };

    match cfg.spacing {
        GridSpacing::Arithmetic => {
            let step = (cfg.upper_price - cfg.lower_price) / n;
            if step <= 0.0 {
                return None;
            }
            if allow_up && mark_price >= cfg.upper_price + step * 0.6 {
                let raw_steps = ((mark_price - cfg.upper_price) / step).floor().max(1.0) as u32;
                let max_steps = cfg
                    .trailing_step_limit
                    .map(|l| l.saturating_sub(shifts_done))
                    .unwrap_or(raw_steps);
                let steps = raw_steps.min(max_steps).max(1);
                let delta = step * (steps as f64);
                let new_lower = quant(cfg.lower_price + delta);
                let new_upper = quant(cfg.upper_price + delta);
                if new_upper <= new_lower {
                    return None;
                }
                return Some(TrailingShift {
                    direction: 1,
                    steps,
                    new_lower,
                    new_upper,
                    new_stop_lower: cfg.stop_lower_price.map(|s| quant(s + delta)),
                    new_stop_upper: cfg.stop_upper_price.map(|s| quant(s + delta)),
                });
            }
            if allow_down && mark_price <= cfg.lower_price - step * 0.6 {
                let raw_steps = ((cfg.lower_price - mark_price) / step).floor().max(1.0) as u32;
                let max_steps = cfg
                    .trailing_step_limit
                    .map(|l| l.saturating_sub(shifts_done))
                    .unwrap_or(raw_steps);
                let steps = raw_steps.min(max_steps).max(1);
                let delta = step * (steps as f64);
                let new_lower = quant(cfg.lower_price - delta);
                let new_upper = quant(cfg.upper_price - delta);
                if new_lower <= spec.tick_size || new_upper <= new_lower {
                    return None;
                }
                return Some(TrailingShift {
                    direction: -1,
                    steps,
                    new_lower,
                    new_upper,
                    new_stop_lower: cfg
                        .stop_lower_price
                        .map(|s| quant((s - delta).max(spec.tick_size))),
                    new_stop_upper: cfg.stop_upper_price.map(|s| quant(s - delta)),
                });
            }
        }
        GridSpacing::Geometric => {
            let ratio = (cfg.upper_price / cfg.lower_price).powf(1.0 / n);
            if !(ratio > 1.0 && ratio.is_finite()) {
                return None;
            }
            if allow_up && mark_price >= cfg.upper_price * (1.0 + (ratio - 1.0) * 0.6) {
                let raw_steps = (mark_price / cfg.upper_price)
                    .log(ratio)
                    .floor()
                    .max(1.0) as u32;
                let max_steps = cfg
                    .trailing_step_limit
                    .map(|l| l.saturating_sub(shifts_done))
                    .unwrap_or(raw_steps);
                let steps = raw_steps.min(max_steps).max(1);
                let mul = ratio.powi(steps as i32);
                return Some(TrailingShift {
                    direction: 1,
                    steps,
                    new_lower: quant(cfg.lower_price * mul),
                    new_upper: quant(cfg.upper_price * mul),
                    new_stop_lower: cfg.stop_lower_price.map(|s| quant(s * mul)),
                    new_stop_upper: cfg.stop_upper_price.map(|s| quant(s * mul)),
                });
            }
            if allow_down && mark_price <= cfg.lower_price / (1.0 + (ratio - 1.0) * 0.6) {
                let raw_steps = (cfg.lower_price / mark_price)
                    .log(ratio)
                    .floor()
                    .max(1.0) as u32;
                let max_steps = cfg
                    .trailing_step_limit
                    .map(|l| l.saturating_sub(shifts_done))
                    .unwrap_or(raw_steps);
                let steps = raw_steps.min(max_steps).max(1);
                let div = ratio.powi(steps as i32);
                let new_lower = quant(cfg.lower_price / div);
                let new_upper = quant(cfg.upper_price / div);
                if new_lower <= spec.tick_size || new_upper <= new_lower {
                    return None;
                }
                return Some(TrailingShift {
                    direction: -1,
                    steps,
                    new_lower,
                    new_upper,
                    new_stop_lower: cfg
                        .stop_lower_price
                        .map(|s| quant((s / div).max(spec.tick_size))),
                    new_stop_upper: cfg.stop_upper_price.map(|s| quant(s / div)),
                });
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{DriftPolicy, GridDirection, OrderPolicy, StopMode, VenueId};

    #[test]
    fn test_trailing_up_arithmetic() {
        let spec = InstrumentSpec {
            venue: VenueId::Bulk,
            symbol: "HYPE-USD".into(),
            base_asset: "HYPE".into(),
            quote_asset: "USD".into(),
            tick_size: 0.01,
            qty_step: 1e-8,
            price_decimals: 2,
            size_decimals: 8,
            min_qty: 0.01,
            min_notional: 10.0,
            max_leverage: 20,
            maker_fee_bps: 0.0,
            taker_fee_bps: 2.5,
            market_id: 1,
        };
        let cfg = GridConfig {
            id: "g-1".into(),
            name: "trail".into(),
            venue: VenueId::Bulk,
            symbol: "HYPE-USD".into(),
            direction: GridDirection::Long,
            spacing: GridSpacing::Arithmetic,
            lower_price: 70.0,
            upper_price: 80.0,
            grid_count: 10, // step = 1.0
            total_margin_usd: 500.0,
            margin_buffer_pct: 12.0,
            leverage: 5,
            qty_per_grid: Some(1.0),
            policy: OrderPolicy::PostOnly,
            stop_mode: StopMode::SoftStop,
            stop_lower_price: Some(68.0),
            stop_upper_price: None,
            soft_stop_confirm_secs: 10,
            out_of_range: OutOfRangeMode::TrailingUp,
            trailing_step_limit: Some(5),
            min_free_margin_usd: 20.0,
            min_liq_distance_pct: 10.0,
            drift_policy: DriftPolicy::Adopt,
            adopt_existing_position: false,
            max_active_orders_per_side: None,
            ..GridConfig::default()
        };
        // No shift inside range
        assert!(evaluate_trailing_shift(&cfg, &spec, 80.4, 0).is_none());
        // Breakout to 81.8 -> shift up 1 step (to 71..81, stop 69)
        let sh = evaluate_trailing_shift(&cfg, &spec, 81.8, 0).unwrap();
        assert_eq!(sh.direction, 1);
        assert_eq!(sh.steps, 1);
        assert_eq!(sh.new_lower, 71.0);
        assert_eq!(sh.new_upper, 81.0);
        assert_eq!(sh.new_stop_lower, Some(69.0));
        // Respects step limit
        assert!(evaluate_trailing_shift(&cfg, &spec, 85.0, 5).is_none());
    }
}
