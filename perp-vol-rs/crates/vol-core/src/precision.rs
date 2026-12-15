use crate::types::{InstrumentSpec, MarketBbo, Side};

fn clean_step_mult(units: f64, step: f64) -> f64 {
    let dec = decimals_for_step(step).min(10) as i32;
    let scale = 10f64.powi(dec);
    (units * step * scale).round() / scale
}

pub fn round_to_step(val: f64, step: f64) -> f64 {
    if !(step > 0.0 && step.is_finite() && val.is_finite()) {
        return val;
    }
    let units = (val / step).round();
    clean_step_mult(units, step)
}

pub fn floor_to_step(val: f64, step: f64) -> f64 {
    if !(step > 0.0 && step.is_finite() && val.is_finite()) {
        return val;
    }
    let units = ((val / step) + 1e-9).floor();
    clean_step_mult(units, step)
}

pub fn ceil_to_step(val: f64, step: f64) -> f64 {
    if !(step > 0.0 && step.is_finite() && val.is_finite()) {
        return val;
    }
    let units = ((val / step) - 1e-9).ceil();
    clean_step_mult(units, step)
}

pub fn round_price(spec: &InstrumentSpec, price: f64, side: Side, passive: bool) -> f64 {
    let raw = match (side, passive) {
        (Side::Buy, true) => floor_to_step(price, spec.tick_size),
        (Side::Sell, true) => ceil_to_step(price, spec.tick_size),
        (Side::Buy, false) => ceil_to_step(price, spec.tick_size),
        (Side::Sell, false) => floor_to_step(price, spec.tick_size),
    };
    raw.max(spec.tick_size)
}

/// Clamp a PostOnly (ALO) price so it NEVER crosses the opposite side of live BBO.
pub fn clamp_post_only_price(
    spec: &InstrumentSpec,
    bbo: &MarketBbo,
    side: Side,
    desired_price: f64,
) -> f64 {
    match side {
        Side::Buy => {
            let max_safe = floor_to_step(bbo.ask - spec.tick_size, spec.tick_size);
            let px = floor_to_step(desired_price, spec.tick_size);
            px.min(max_safe).max(spec.tick_size)
        }
        Side::Sell => {
            let min_safe = ceil_to_step(bbo.bid + spec.tick_size, spec.tick_size);
            let px = ceil_to_step(desired_price, spec.tick_size);
            px.max(min_safe).max(spec.tick_size)
        }
    }
}

/// Quantize a shared base quantity cleanly across TWO venues (so Primary and Hedge trade the exact same size).
pub fn quantize_common_qty(
    primary: &InstrumentSpec,
    hedge: &InstrumentSpec,
    raw_qty: f64,
    price: f64,
) -> Option<f64> {
    if !(raw_qty > 0.0 && price > 0.0) {
        return None;
    }
    // Use the coarser step size so both venues represent the exact same base quantity.
    let step = primary.qty_step.max(hedge.qty_step);
    let q = floor_to_step(raw_qty, step);
    let min_q = primary.min_qty.max(hedge.min_qty);
    let min_ntl = primary.min_notional.max(hedge.min_notional);
    if q < min_q || q * price < min_ntl {
        // Try rounding up once if raw_qty was just barely below min_notional
        let q_up = ceil_to_step((min_ntl / price).max(min_q), step);
        if q_up * price <= raw_qty * price * 1.25 && q_up >= min_q && q_up * price >= min_ntl {
            return Some(q_up);
        }
        return None;
    }
    Some(q)
}

pub fn decimals_for_step(step: f64) -> u32 {
    if !(step > 0.0 && step.is_finite()) {
        return 4;
    }
    let s = format!("{:.10}", step);
    let trimmed = s.trim_end_matches('0');
    if let Some(pos) = trimmed.find('.') {
        let dec = trimmed.len() - pos - 1;
        dec.min(10) as u32
    } else {
        0
    }
}

pub fn format_decimal_fixed(val: f64, decimals: u32) -> String {
    let d = decimals.min(12) as usize;
    let s = format!("{:.*}", d, val);
    if s.contains('.') {
        let trimmed = s.trim_end_matches('0').trim_end_matches('.');
        if trimmed.is_empty() || trimmed == "-0" {
            "0".to_string()
        } else {
            trimmed.to_string()
        }
    } else {
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::VenueId;

    fn test_spec(venue: VenueId, tick: f64, step: f64, min_ntl: f64) -> InstrumentSpec {
        InstrumentSpec {
            venue,
            symbol: "ETH".into(),
            venue_symbol: venue.native_symbol("ETH"),
            market_id: 1,
            tick_size: tick,
            qty_step: step,
            price_decimals: 2,
            size_decimals: 4,
            min_qty: step,
            min_notional: min_ntl,
            max_leverage: 20.0,
            maker_fee_bps: 0.0,
            taker_fee_bps: 3.0,
        }
    }

    #[test]
    fn post_only_clamp_prevents_crossing() {
        let spec = test_spec(VenueId::Bulk, 0.1, 0.001, 5.0);
        let bbo = MarketBbo {
            bid: 3000.0,
            ask: 3000.2,
            bid_size: 5.0,
            ask_size: 5.0,
            mark: 3000.1,
            funding_rate_hourly: 0.0,
            ts_ms: 1000,
        };
        assert_eq!(clamp_post_only_price(&spec, &bbo, Side::Buy, 3000.5), 3000.1);
        assert_eq!(clamp_post_only_price(&spec, &bbo, Side::Sell, 2999.8), 3000.1);
    }

    #[test]
    fn common_qty_respects_coarser_step_and_min_notional() {
        let bulk = test_spec(VenueId::Bulk, 0.1, 0.001, 5.0);
        let lighter = test_spec(VenueId::Lighter, 0.01, 0.01, 10.0);
        let q = quantize_common_qty(&bulk, &lighter, 0.0834, 3000.0).unwrap();
        assert!((q - 0.08).abs() < 1e-9);
    }
}
