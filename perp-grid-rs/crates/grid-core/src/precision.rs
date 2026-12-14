/// Precision, tick/step quantization, HL 5-sigfig rounding, and scientific-notation-free formatting.

pub fn round_to_tick(price: f64, tick: f64) -> f64 {
    if tick <= 0.0 || !price.is_finite() {
        return price;
    }
    let steps = (price / tick).round();
    clean_float(steps * tick, decimals_for_step(tick))
}

pub fn floor_to_tick(price: f64, tick: f64) -> f64 {
    if tick <= 0.0 || !price.is_finite() {
        return price;
    }
    let steps = ((price / tick) + 1e-12).floor();
    clean_float(steps * tick, decimals_for_step(tick))
}

pub fn ceil_to_tick(price: f64, tick: f64) -> f64 {
    if tick <= 0.0 || !price.is_finite() {
        return price;
    }
    let steps = ((price / tick) - 1e-12).ceil();
    clean_float(steps * tick, decimals_for_step(tick))
}

pub fn floor_to_step(qty: f64, step: f64) -> f64 {
    if step <= 0.0 || !qty.is_finite() || qty <= 0.0 {
        return 0.0;
    }
    let steps = ((qty / step) + 1e-12).floor();
    clean_float(steps * step, decimals_for_step(step))
}

pub fn round_to_step(qty: f64, step: f64) -> f64 {
    if step <= 0.0 || !qty.is_finite() || qty <= 0.0 {
        return 0.0;
    }
    let steps = (qty / step).round();
    clean_float(steps * step, decimals_for_step(step))
}

/// Hyperliquid rule: prices have at most 5 significant figures and at most `6 - sz_decimals` decimal places.
pub fn quantize_hl_price(price: f64, sz_decimals: u32) -> f64 {
    if price <= 0.0 || !price.is_finite() {
        return 0.0;
    }
    let max_dec = 6u32.saturating_sub(sz_decimals);
    if price >= 100_000.0 {
        return price.round();
    }
    let mag = price.abs().log10().floor() as i32;
    let sig_dec = (4 - mag).max(0) as u32;
    let dec = sig_dec.min(max_dec);
    clean_float(price, dec)
}

pub fn decimals_for_step(step: f64) -> u32 {
    if step <= 0.0 || !step.is_finite() {
        return 8;
    }
    let s = format_decimal_fixed(step, 12);
    if let Some(dot) = s.find('.') {
        s[dot + 1..].len() as u32
    } else {
        0
    }
}

pub fn clean_float(v: f64, max_decimals: u32) -> f64 {
    let scale = 10f64.powi(max_decimals.min(12) as i32);
    (v * scale).round() / scale
}

/// Formats a finite decimal WITHOUT scientific notation (e.g. `1e-8` -> `"0.00000001"`),
/// stripping trailing fractional zeros.
pub fn format_decimal_fixed(v: f64, max_decimals: u32) -> String {
    if !v.is_finite() {
        return "0".to_string();
    }
    let dec = max_decimals.min(12) as usize;
    let normalized = if v.abs() < 10f64.powi(-(dec as i32) - 1) {
        0.0
    } else {
        v
    };
    let s = format!("{:.prec$}", normalized, prec = dec);
    if dec == 0 {
        return if s == "-0" { "0".to_string() } else { s };
    }
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "-0" {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_no_scientific_notation_for_small_dust() {
        assert_eq!(format_decimal_fixed(1e-8, 8), "0.00000001");
        assert_eq!(format_decimal_fixed(1.01536243, 8), "1.01536243");
        assert_eq!(format_decimal_fixed(73.4500000, 4), "73.45");
        assert_eq!(format_decimal_fixed(73.0, 4), "73");
        assert_eq!(format_decimal_fixed(-0.0, 8), "0");
    }

    #[test]
    fn test_hl_5_sigfig() {
        assert_eq!(quantize_hl_price(3456.789, 4), 3456.8);
        assert_eq!(quantize_hl_price(73.4567, 2), 73.457);
        assert_eq!(quantize_hl_price(0.1234567, 0), 0.12346);
        assert_eq!(quantize_hl_price(105123.4, 5), 105123.0);
    }

    #[test]
    fn test_tick_and_step() {
        assert_eq!(round_to_tick(73.451, 0.05), 73.45);
        assert_eq!(floor_to_step(1.015362439, 1e-8), 1.01536243);
        assert_eq!(decimals_for_step(0.05), 2);
        assert_eq!(decimals_for_step(1e-8), 8);
    }
}
