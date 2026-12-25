use crate::config::ResolvedPool;

pub const Q96: f64 = 79_228_162_514_264_337_593_543_950_336.0; // 2^96

/// Live single-block snapshot of a concentrated-liquidity pool (V3 / Slipstream CL / Algebra).
#[derive(Debug, Clone)]
pub struct PoolState {
    pub pool_id: usize,
    pub block_number: u64,
    pub sqrt_price_x96: f64,
    pub tick: i32,
    pub liquidity: f64, // active in-tick uint128 liquidity L
    pub fee_bps: f64,
    /// Human price of 1 token0 expressed in token1
    pub price_0_in_1: f64,
    /// Human price of 1 token1 expressed in token0
    pub price_1_in_0: f64,
    /// Active single-tick virtual reserve of token0 (human units)
    pub virtual_res0: f64,
    /// Active single-tick virtual reserve of token1 (human units)
    pub virtual_res1: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct SwapQuote {
    pub amount_out: f64,
    pub effective_price: f64, // amount_out / amount_in
    pub spot_price: f64,      // pre-fee zero-impact marginal price
    pub price_impact_bps: f64,
    pub fee_bps: f64,
}

impl PoolState {
    pub fn from_raw(
        pool: &ResolvedPool,
        block_number: u64,
        sqrt_price_x96: f64,
        tick: i32,
        liquidity: u128,
        dynamic_fee_bps: Option<f64>,
    ) -> Option<Self> {
        if sqrt_price_x96 <= 0.0 || liquidity == 0 {
            return None;
        }
        let s = sqrt_price_x96 / Q96;
        if !s.is_finite() || s <= 0.0 {
            return None;
        }
        let dec0 = 10.0_f64.powi(pool.token0.decimals as i32);
        let dec1 = 10.0_f64.powi(pool.token1.decimals as i32);
        let dec_scale = 10.0_f64.powi(pool.token0.decimals as i32 - pool.token1.decimals as i32);
        let price_0_in_1 = s * s * dec_scale;
        if !price_0_in_1.is_finite() || price_0_in_1 <= 0.0 {
            return None;
        }
        let price_1_in_0 = 1.0 / price_0_in_1;
        let liq_f = liquidity as f64;
        // Virtual single-tick reserves in human units:
        // x_virt_raw = L / s, y_virt_raw = L * s
        let virtual_res0 = (liq_f / s) / dec0;
        let virtual_res1 = (liq_f * s) / dec1;

        Some(Self {
            pool_id: pool.id,
            block_number,
            sqrt_price_x96,
            tick,
            liquidity: liq_f,
            fee_bps: dynamic_fee_bps.unwrap_or(pool.fee_bps),
            price_0_in_1,
            price_1_in_0,
            virtual_res0,
            virtual_res1,
        })
    }

    /// Simulates swapping `amount_in` (human units) within the active V3 tick (`constant L`).
    /// Returns `None` if `amount_in <= 0` or if price impact exceeds `max_price_impact_bps`.
    pub fn quote_swap(
        &self,
        zero_for_one: bool,
        amount_in: f64,
        max_price_impact_bps: f64,
    ) -> Option<SwapQuote> {
        if amount_in <= 0.0 || self.liquidity <= 0.0 {
            return None;
        }
        let fee_mult = 1.0 - self.fee_bps / 10_000.0;
        if fee_mult <= 0.0 {
            return None;
        }
        let amt_eff = amount_in * fee_mult;

        let (spot_price, v_in) = if zero_for_one {
            (self.price_0_in_1, self.virtual_res0)
        } else {
            (self.price_1_in_0, self.virtual_res1)
        };
        if v_in <= 0.0 || !v_in.is_finite() {
            return None;
        }

        // Exact single-tick constant-L V3 formula in human units:
        //   amount_out = spot_price * amt_eff / (1 + amt_eff / v_in)
        // Proof:
        //   zeroForOne: dy_raw = L * s^2 * dx_eff_raw / (L + dx_eff_raw * s)
        //             = (s^2 * dx_eff_raw) / (1 + dx_eff_raw / (L/s))
        //             => dy_human = price_0_in_1 * dx_eff_human / (1 + dx_eff_human / virtual_res0)
        //   oneForZero: dx_raw = (dy_eff_raw / s^2) / (1 + dy_eff_raw / (L*s))
        //             => dx_human = price_1_in_0 * dy_eff_human / (1 + dy_eff_human / virtual_res1)
        let impact_frac = amt_eff / v_in;
        let price_impact_bps = (impact_frac / (1.0 + impact_frac)) * 10_000.0;
        if price_impact_bps > max_price_impact_bps {
            return None;
        }
        let amount_out = (spot_price * amt_eff) / (1.0 + impact_frac);
        if !amount_out.is_finite() || amount_out <= 0.0 {
            return None;
        }
        Some(SwapQuote {
            amount_out,
            effective_price: amount_out / amount_in,
            spot_price,
            price_impact_bps,
            fee_bps: self.fee_bps,
        })
    }

    /// Approximate active single-tick virtual liquidity in USD (one-sided virtual reserve * price).
    pub fn virtual_liq_usd(&self, token0_usd: f64, token1_usd: f64) -> f64 {
        let v0 = if token0_usd > 0.0 {
            self.virtual_res0 * token0_usd
        } else {
            0.0
        };
        let v1 = if token1_usd > 0.0 {
            self.virtual_res1 * token1_usd
        } else {
            0.0
        };
        v0.max(v1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ResolvedPool, TokenConfig};

    fn make_whype_usdc_pool() -> ResolvedPool {
        ResolvedPool {
            id: 0,
            name: "PRJX-WHYPE-USDC-5bp".into(),
            dex: "ProjectXV3".into(),
            kind: "v3".into(),
            address: [0u8; 20],
            address_hex: "0x0".into(),
            token0: TokenConfig {
                symbol: "WHYPE".into(),
                address: "0x5555555555555555555555555555555555555555".into(),
                decimals: 18,
                is_stable: false,
                hc_symbol: Some("HYPE".into()),
            },
            token1: TokenConfig {
                symbol: "USDC".into(),
                address: "0xb88339cb7199b77e23db6e890353e22632ba630f".into(),
                decimals: 6,
                is_stable: true,
                hc_symbol: None,
            },
            fee_bps: 5.0,
        }
    }

    #[test]
    fn test_v3_price_and_swap_conservation() {
        let pool = make_whype_usdc_pool();
        // Target price: 1 WHYPE = 66.0 USDC
        // p_raw = 66.0 * 10^(6-18) = 66e-12 => s = sqrt(66e-12)
        let s = (66.0_f64 * 1e-12).sqrt();
        let sqrt_p = s * Q96;
        // Choose L so virtual_res1 = 1_000_000 USDC => L * s = 1e12 => L = 1e12 / s
        let liq = (1e12 / s) as u128;
        let state = PoolState::from_raw(&pool, 100, sqrt_p, 0, liq, None).unwrap();

        assert!((state.price_0_in_1 - 66.0).abs() < 1e-9);
        assert!((state.virtual_res1 - 1_000_000.0).abs() < 1.0);
        assert!((state.virtual_res0 - 1_000_000.0 / 66.0).abs() < 1.0);

        // Swap 10 WHYPE (~$660) -> USDC
        let q = state.quote_swap(true, 10.0, 50.0).unwrap();
        // Gross = 660, after 5bp fee = 659.67, after ~6.6bp price impact (~$0.43) => ~$659.23
        assert!(q.amount_out > 659.0 && q.amount_out < 659.67);
        assert!(q.price_impact_bps > 5.0 && q.price_impact_bps < 8.0);

        // Swap $1,000 USDC -> WHYPE
        let q2 = state.quote_swap(false, 1000.0, 50.0).unwrap();
        let expected_zero_impact = (1000.0 * 0.9995) / 66.0;
        assert!(q2.amount_out < expected_zero_impact);
        assert!((q2.price_impact_bps - 9.985).abs() < 0.2);
    }

    #[test]
    fn test_price_impact_cap_rejects_shallow_pool() {
        let pool = make_whype_usdc_pool();
        let s = (66.0_f64 * 1e-12).sqrt();
        // Shallow pool: only $1,000 virtual USDC reserve
        let liq = (1e9 / s) as u128;
        let state = PoolState::from_raw(&pool, 100, s * Q96, 0, liq, None).unwrap();
        // $500 trade on $1,000 virtual pool has ~3333bp impact -> must be rejected under 45bp cap!
        assert!(state.quote_swap(false, 500.0, 45.0).is_none());
    }
}
