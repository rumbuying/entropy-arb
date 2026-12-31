use crate::precision::{quantize_hl_price, round_to_tick};
use crate::types::{
    Candle, GridDirection, GridRecommendation, InstrumentSpec, MarketSnapshotMeta, RegimeMetrics,
    ScannerCandidate,
};

/// Compute EMA series over slice of close prices.
pub fn compute_ema(values: &[f64], period: usize) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let p = period.max(1) as f64;
    let k = 2.0 / (p + 1.0);
    let mut ema = values[0];
    for &v in &values[1..] {
        ema = v * k + ema * (1.0 - k);
    }
    ema
}

/// Compute Wilder ATR(14), ADX(14), EMA(20/50), Choppiness efficiency ratio, and recent flash-move speed.
/// Assumes candles are chronologically sorted (oldest -> newest).
pub fn compute_regime_metrics(candles: &[Candle], bars_per_day: f64) -> RegimeMetrics {
    if candles.len() < 3 {
        return RegimeMetrics::default();
    }
    let closes: Vec<f64> = candles.iter().map(|c| c.close).collect();
    let last = *candles.last().unwrap();
    let last_px = last.close.max(1e-12);

    let period = 14usize;
    let mut trs = Vec::with_capacity(candles.len() - 1);
    let mut plus_dms = Vec::with_capacity(candles.len() - 1);
    let mut minus_dms = Vec::with_capacity(candles.len() - 1);

    for w in candles.windows(2) {
        let prev = w[0];
        let cur = w[1];
        let tr = (cur.high - cur.low)
            .max((cur.high - prev.close).abs())
            .max((cur.low - prev.close).abs());
        trs.push(tr);

        let up_move = cur.high - prev.high;
        let down_move = prev.low - cur.low;
        let pdm = if up_move > down_move && up_move > 0.0 {
            up_move
        } else {
            0.0
        };
        let mdm = if down_move > up_move && down_move > 0.0 {
            down_move
        } else {
            0.0
        };
        plus_dms.push(pdm);
        minus_dms.push(mdm);
    }

    // Wilder smoothing for ATR & DI/ADX
    let n = trs.len();
    let init_len = period.min(n);
    let mut sm_tr: f64 = trs[..init_len].iter().sum::<f64>() / (init_len as f64);
    let mut sm_pdm: f64 = plus_dms[..init_len].iter().sum::<f64>() / (init_len as f64);
    let mut sm_mdm: f64 = minus_dms[..init_len].iter().sum::<f64>() / (init_len as f64);

    let mut dxs = Vec::with_capacity(n);
    let push_dx = |tr: f64, pdm: f64, mdm: f64, out: &mut Vec<f64>| -> (f64, f64) {
        if tr <= 1e-12 {
            out.push(0.0);
            return (0.0, 0.0);
        }
        let pdi = 100.0 * (pdm / tr);
        let mdi = 100.0 * (mdm / tr);
        let denom = pdi + mdi;
        let dx = if denom > 1e-12 {
            100.0 * (pdi - mdi).abs() / denom
        } else {
            0.0
        };
        out.push(dx);
        (pdi, mdi)
    };

    let (mut last_pdi, mut last_mdi) = push_dx(sm_tr, sm_pdm, sm_mdm, &mut dxs);
    let pf = period as f64;
    for i in init_len..n {
        sm_tr = (sm_tr * (pf - 1.0) + trs[i]) / pf;
        sm_pdm = (sm_pdm * (pf - 1.0) + plus_dms[i]) / pf;
        sm_mdm = (sm_mdm * (pf - 1.0) + minus_dms[i]) / pf;
        let (pdi, mdi) = push_dx(sm_tr, sm_pdm, sm_mdm, &mut dxs);
        last_pdi = pdi;
        last_mdi = mdi;
    }

    let adx_14 = if dxs.is_empty() {
        0.0
    } else {
        let alen = period.min(dxs.len());
        let mut adx = dxs[..alen].iter().sum::<f64>() / (alen as f64);
        for &dx in &dxs[alen..] {
            adx = (adx * (pf - 1.0) + dx) / pf;
        }
        adx
    };

    let atr_pct = (sm_tr / last_px) * 100.0;
    let daily_atr_pct = atr_pct * bars_per_day.max(1.0).sqrt();

    // Choppiness / Oscillation Ratio & 7d Kaufman Efficiency Ratio
    // High choppiness (> 6) / low ER (< 0.15) = oscillates cleanly without drifting away (ideal for grid!)
    let w_fast = ((2.0 * bars_per_day.max(1.0)).round() as usize).clamp(4, 240);
    let w_slow = ((7.0 * bars_per_day.max(1.0)).round() as usize).clamp(8, 720);
    let w_don = ((10.0 * bars_per_day.max(1.0)).round() as usize).clamp(10, 960);

    let lookback_start = candles.len().saturating_sub(w_slow);
    let slice = &candles[lookback_start..];
    let mut path = 0.0;
    for w in slice.windows(2) {
        path += (w[1].close - w[0].close).abs();
    }
    let raw_net_disp = (slice.last().unwrap().close - slice[0].close).abs();
    let net_disp = raw_net_disp.max(last_px * 0.005);
    let choppiness_ratio = (path / net_disp).min(50.0);
    let efficiency_ratio_7d = if path > 1e-12 {
        (raw_net_disp / path).clamp(0.0, 1.0)
    } else {
        0.0
    };

    // Strictly causal prior 10-day Close Donchian High/Low (excludes the latest candle!)
    let prev_closes = if closes.len() > 1 {
        let don_start = (closes.len() - 1).saturating_sub(w_don);
        &closes[don_start..closes.len() - 1]
    } else {
        &closes[..]
    };
    let (donchian_high_10d, donchian_low_10d) = if prev_closes.is_empty() {
        (last_px, last_px)
    } else {
        let hi = prev_closes
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let lo = prev_closes
            .iter()
            .copied()
            .fold(f64::INFINITY, f64::min);
        (
            if hi.is_finite() { hi } else { last_px },
            if lo.is_finite() { lo } else { last_px },
        )
    };

    let prev_close = candles[candles.len() - 2].close.max(1e-12);
    let last_bar_change_pct = ((last.close - prev_close) / prev_close) * 100.0;

    // 3-bar peak-to-trough drop & pump speed (for flash-crash / knife-catching guard)
    let tail3 = &candles[candles.len().saturating_sub(3)..];
    let hi3 = tail3.iter().map(|c| c.high).fold(0.0_f64, f64::max).max(1e-12);
    let lo3 = tail3
        .iter()
        .map(|c| c.low)
        .fold(f64::INFINITY, f64::min)
        .max(1e-12);
    let recent_3bar_drop_pct = ((hi3 - last.close) / hi3 * 100.0).max(0.0);
    let recent_3bar_pump_pct = ((last.close - lo3) / lo3 * 100.0).max(0.0);

    RegimeMetrics {
        atr_abs: sm_tr,
        atr_pct,
        daily_atr_pct,
        adx_14,
        plus_di: last_pdi,
        minus_di: last_mdi,
        ema_20: compute_ema(&closes, 20),
        ema_50: compute_ema(&closes, 50),
        choppiness_ratio,
        last_bar_change_pct,
        recent_3bar_drop_pct,
        recent_3bar_pump_pct,
        ema_fast_2d: compute_ema(&closes, w_fast),
        ema_slow_7d: compute_ema(&closes, w_slow),
        efficiency_ratio_7d,
        donchian_high_10d,
        donchian_low_10d,
    }
}

/// Evaluate whether the trend / knife-catching guard should pause new entries.
/// Returns `Some(reason)` when new entries should be paused (TP exits ALWAYS remain active!).
pub fn check_trend_pause(
    direction: GridDirection,
    metrics: &RegimeMetrics,
    adx_threshold: f64,
    flash_drop_pct: f64,
) -> Option<String> {
    if metrics.atr_pct <= 0.0 {
        return None;
    }
    match direction {
        GridDirection::Long => {
            if metrics.recent_3bar_drop_pct >= flash_drop_pct {
                return Some(format!(
                    "flash_drop_guard(3bar_drop={:.2}% >= {:.1}%)",
                    metrics.recent_3bar_drop_pct, flash_drop_pct
                ));
            }
            if metrics.adx_14 >= adx_threshold && metrics.minus_di > metrics.plus_di + 4.0 {
                return Some(format!(
                    "downtrend_adx_guard(ADX={:.1}, -DI={:.1} > +DI={:.1})",
                    metrics.adx_14, metrics.minus_di, metrics.plus_di
                ));
            }
        }
        GridDirection::Short => {
            if metrics.recent_3bar_pump_pct >= flash_drop_pct {
                return Some(format!(
                    "flash_pump_guard(3bar_pump={:.2}% >= {:.1}%)",
                    metrics.recent_3bar_pump_pct, flash_drop_pct
                ));
            }
            if metrics.adx_14 >= adx_threshold && metrics.plus_di > metrics.minus_di + 4.0 {
                return Some(format!(
                    "uptrend_adx_guard(ADX={:.1}, +DI={:.1} > -DI={:.1})",
                    metrics.adx_14, metrics.plus_di, metrics.minus_di
                ));
            }
        }
        GridDirection::Neutral => {
            if metrics.recent_3bar_drop_pct >= flash_drop_pct
                || metrics.recent_3bar_pump_pct >= flash_drop_pct
            {
                return Some(format!(
                    "flash_move_guard(drop={:.2}%, pump={:.2}%)",
                    metrics.recent_3bar_drop_pct, metrics.recent_3bar_pump_pct
                ));
            }
            if metrics.adx_14 >= adx_threshold + 5.0 {
                return Some(format!("strong_trend_adx_guard(ADX={:.1})", metrics.adx_14));
            }
        }
    }
    None
}

fn quantize_px(px: f64, spec: &InstrumentSpec) -> f64 {
    if spec.venue.is_hyperliquid() {
        quantize_hl_price(px, spec.size_decimals)
    } else {
        round_to_tick(px, spec.tick_size)
    }
}

/// Recommend ATR-normalized range, grid count, leverage, and stop prices for a symbol.
pub fn recommend_grid_params(
    candles: &[Candle],
    spec: &InstrumentSpec,
    funding_apr_pct: f64,
    direction: GridDirection,
    bars_per_day: f64,
) -> GridRecommendation {
    let metrics = compute_regime_metrics(candles, bars_per_day);
    let ref_px = candles.last().map(|c| c.close).unwrap_or(100.0);
    // Range half-width = clamp(2.4 * daily_atr_pct, 5%, 22%)
    let half_pct = (metrics.daily_atr_pct * 2.4).clamp(5.0, 22.0) / 100.0;

    let (raw_lo, raw_hi) = match direction {
        GridDirection::Long => (ref_px * (1.0 - half_pct * 0.90), ref_px * (1.0 + half_pct * 1.15)),
        GridDirection::Short => (ref_px * (1.0 - half_pct * 1.15), ref_px * (1.0 + half_pct * 0.90)),
        GridDirection::Neutral => (ref_px * (1.0 - half_pct), ref_px * (1.0 + half_pct)),
    };
    let lower_price = quantize_px(raw_lo.max(spec.tick_size), spec);
    let upper_price = quantize_px(raw_hi.max(lower_price + spec.tick_size * 5.0), spec);

    // Target grid spacing = max(0.75 * hourly ATR%, 6 * roundtrip maker fee, 0.45%)
    let fee_floor_pct = (spec.maker_fee_bps * 2.0 / 100.0) * 6.0;
    let target_step_pct = (metrics.atr_pct * 0.85).max(fee_floor_pct).max(0.45).min(2.5);
    let span_pct = ((upper_price / lower_price).ln()) * 100.0;
    let grid_count = ((span_pct / target_step_pct).round() as usize).clamp(8, 36);
    let est_step_pct = ((upper_price / lower_price).powf(1.0 / grid_count as f64) - 1.0) * 100.0;

    let recommended_leverage = if metrics.daily_atr_pct > 7.0 {
        3
    } else if metrics.daily_atr_pct > 4.0 {
        4
    } else {
        5
    }
    .min(spec.max_leverage.max(1));

    let stop_lower_price = match direction {
        GridDirection::Long | GridDirection::Neutral => {
            Some(quantize_px((lower_price * 0.965).max(spec.tick_size), spec))
        }
        GridDirection::Short => None,
    };
    let stop_upper_price = match direction {
        GridDirection::Short | GridDirection::Neutral => Some(quantize_px(upper_price * 1.035, spec)),
        GridDirection::Long => None,
    };

    let rationale = format!(
        "日波幅 ATR={:.2}% · 震荡比={:.1} · ADX={:.1} · 资金费={:+.1}% APR · 推荐单格约 {:.2}%",
        metrics.daily_atr_pct, metrics.choppiness_ratio, metrics.adx_14, funding_apr_pct, est_step_pct
    );

    GridRecommendation {
        venue: spec.venue,
        symbol: spec.symbol.clone(),
        direction,
        reference_price: ref_px,
        lower_price,
        upper_price,
        grid_count,
        recommended_leverage,
        stop_lower_price,
        stop_upper_price,
        est_step_pct,
        metrics,
        funding_apr_pct,
        rationale,
    }
}

/// Score a market candidate (0..100) for the Grid Opportunity Scanner.
/// High score rewards: choppy oscillating price action + healthy ATR + low ADX + 0 maker fee + low min_notional + benign funding.
pub fn score_scanner_candidate(
    meta: &MarketSnapshotMeta,
    candles: &[Candle],
    spec: &InstrumentSpec,
) -> ScannerCandidate {
    let m = compute_regime_metrics(candles, 24.0);

    // Suggest direction aligned with trend & funding yield
    let suggested_direction = if m.adx_14 > 28.0 && m.ema_20 > m.ema_50 * 1.005 {
        GridDirection::Long
    } else if m.adx_14 > 28.0 && m.ema_20 < m.ema_50 * 0.995 && meta.funding_apr_pct >= 0.0 {
        GridDirection::Short
    } else if meta.funding_apr_pct > 25.0 {
        GridDirection::Neutral // neutral collects funding on upside rallies
    } else {
        GridDirection::Neutral
    };

    let rec = recommend_grid_params(candles, spec, meta.funding_apr_pct, suggested_direction, 24.0);

    // Scoring breakdown (max 100):
    // 1. Choppiness (oscillation without runaway drift): up to 32 pts
    let chop_pts = ((m.choppiness_ratio - 1.5).max(0.0) / 10.5 * 32.0).min(32.0);
    // 2. Sweet-spot daily volatility (2.0%..7.5% ideal for perp grid): up to 24 pts
    let vol_pts = if m.daily_atr_pct < 0.8 {
        4.0
    } else if m.daily_atr_pct <= 7.5 {
        (m.daily_atr_pct / 5.0 * 24.0).min(24.0)
    } else {
        (24.0 - (m.daily_atr_pct - 7.5) * 1.6).max(6.0)
    };
    // 3. Low ADX (range-bound bonus): up to 18 pts
    let adx_pts = ((38.0 - m.adx_14).max(0.0) / 24.0 * 18.0).min(18.0);
    // 4. Fee & accessibility (0-fee & low min_notional): up to 16 pts
    let fee_pts = if meta.maker_fee_bps <= 0.01 {
        12.0
    } else if meta.maker_fee_bps <= 1.2 {
        8.0
    } else {
        3.0
    } + if meta.min_notional <= 12.0 { 4.0 } else { 0.0 };
    // 5. Funding friendliness & liquidity: up to 10 pts
    let funding_penalty = (meta.funding_apr_pct.abs() - 25.0).max(0.0) * 0.2;
    let liq_pts = if meta.volume_24h_usd >= 50_000_000.0 {
        10.0
    } else if meta.volume_24h_usd >= 5_000_000.0 {
        7.0
    } else {
        3.0
    };

    let score = (chop_pts + vol_pts + adx_pts + fee_pts + liq_pts - funding_penalty).clamp(0.0, 100.0);

    let regime_tag = if m.adx_14 >= 32.0 {
        if m.plus_di > m.minus_di {
            "强多趋势".into()
        } else {
            "强空趋势".into()
        }
    } else if m.choppiness_ratio >= 7.0 && m.daily_atr_pct >= 2.0 {
        "黄金震荡".into()
    } else if m.daily_atr_pct < 1.5 {
        "低波窄幅".into()
    } else {
        "温和震荡".into()
    };

    ScannerCandidate {
        venue: meta.venue,
        symbol: meta.symbol.clone(),
        mark_price: meta.mark_price,
        change_24h_pct: meta.change_24h_pct,
        volume_24h_usd: meta.volume_24h_usd,
        funding_apr_pct: meta.funding_apr_pct,
        maker_fee_bps: meta.maker_fee_bps,
        min_notional: meta.min_notional,
        atr_daily_pct: m.daily_atr_pct,
        adx_14: m.adx_14,
        choppiness_ratio: m.choppiness_ratio,
        score,
        suggested_direction,
        suggested_lower: rec.lower_price,
        suggested_upper: rec.upper_price,
        suggested_grid_count: rec.grid_count,
        regime_tag,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::VenueId;

    fn sample_spec() -> InstrumentSpec {
        InstrumentSpec {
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
        }
    }

    #[test]
    fn test_choppy_vs_trending_regime_scoring() {
        let spec = sample_spec();
        // Choppy oscillating candles around 50,000
        let choppy: Vec<Candle> = (0..100)
            .map(|i| {
                let wave = if i % 2 == 0 { 450.0 } else { -450.0 };
                let c = 50_000.0 + wave;
                Candle {
                    ts_ms: i * 3_600_000,
                    open: 50_000.0,
                    high: c + 250.0,
                    low: c - 250.0,
                    close: c,
                    volume: 100.0,
                }
            })
            .collect();
        // Strong monotonic downtrend candles
        let downtrend: Vec<Candle> = (0..100)
            .map(|i| {
                let c = 60_000.0 - (i as f64) * 220.0;
                Candle {
                    ts_ms: i * 3_600_000,
                    open: c + 180.0,
                    high: c + 210.0,
                    low: c - 40.0,
                    close: c,
                    volume: 100.0,
                }
            })
            .collect();

        let meta = MarketSnapshotMeta {
            venue: VenueId::Bulk,
            symbol: "BTC-USD".into(),
            mark_price: 50_000.0,
            change_24h_pct: 0.2,
            volume_24h_usd: 100_000_000.0,
            funding_apr_pct: 8.0,
            maker_fee_bps: 0.0,
            min_notional: 5.0,
            ts_ms: 1,
        };
        let s_chop = score_scanner_candidate(&meta, &choppy, &spec);
        let s_trend = score_scanner_candidate(&meta, &downtrend, &spec);
        assert!(
            s_chop.score > s_trend.score + 15.0,
            "choppy ({:.1}) should clearly outscore monotonic trend ({:.1})",
            s_chop.score,
            s_trend.score
        );

        let m_down = compute_regime_metrics(&downtrend, 24.0);
        assert!(
            check_trend_pause(GridDirection::Long, &m_down, 30.0, 3.0).is_some(),
            "downtrend should trigger long trend pause (ADX={:.1})",
            m_down.adx_14
        );
        // Causal Donchian check: monotonically falling last close must be strictly below prior 10d low
        let last_down = downtrend.last().unwrap().close;
        assert!(
            last_down < m_down.donchian_low_10d,
            "expected causal breakdown {last_down} < donchian_low_10d {}",
            m_down.donchian_low_10d
        );

        // Causal upside breakout check: last close strictly above prior 10d high
        let uptrend: Vec<Candle> = (0..100)
            .map(|i| {
                let c = 40_000.0 + (i as f64) * 200.0;
                Candle {
                    ts_ms: i * 3_600_000,
                    open: c - 150.0,
                    high: c + 50.0,
                    low: c - 180.0,
                    close: c,
                    volume: 100.0,
                }
            })
            .collect();
        let m_up = compute_regime_metrics(&uptrend, 24.0);
        let last_up = uptrend.last().unwrap().close;
        assert!(
            last_up > m_up.donchian_high_10d,
            "expected causal breakout {last_up} > donchian_high_10d {}",
            m_up.donchian_high_10d
        );
    }
}
