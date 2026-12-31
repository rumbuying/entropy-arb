//! Reproduce Morpho's integer health comparison using a market read *after*
//! accrueInterest in the same simulated Multicall3 transaction.
use crate::abi::{
    encode_address_word, encode_morpho_market, encode_u256_u128, read_u128_word,
    u256_word_to_f64, Call3, Call3Result, DecodedMorphoMarketParams, DecodedMorphoPosition,
    SEL_MORPHO_ORACLE_PRICE,
};
use crate::tx::keccak256;
use anyhow::{ensure, Context, Result};
use k256::elliptic_curve::bigint::{CheckedMul, Encoding, NonZero, U256};

/// Only for eth_call. The temporary accrual invokes the configured IRM with
/// the block's timestamp. No state persists after the aggregate returns.
pub fn market_calls(
    pool: [u8; 20],
    id: &[u8; 32],
    mp: &DecodedMorphoMarketParams,
) -> [Call3; 3] {
    let signature = b"accrueInterest((address,address,address,address,uint256))";
    let mut accrue = keccak256(signature)[..4].to_vec();
    for addr in [&mp.loan_token, &mp.collateral_token, &mp.oracle, &mp.irm] {
        accrue.extend_from_slice(&encode_address_word(addr));
    }
    accrue.extend_from_slice(&encode_u256_u128(mp.lltv_raw));
    [
        Call3 { target: pool, allow_failure: true, call_data: accrue },
        Call3 { target: pool, allow_failure: true, call_data: encode_morpho_market(id) },
        Call3 { target: mp.oracle, allow_failure: true, call_data: SEL_MORPHO_ORACLE_PRICE.to_vec() },
    ]
}

pub struct AccruedMarket {
    assets: u128,
    shares: u128,
    price: U256,
    market_raw: [u8; 192],
}

/// Estimates seconds until pure interest accrual pushes a healthy Morpho position (`hf >= 1.0`)
/// below `1.0`, given `borrow_rate_per_sec` (continuous WAD rate per second, i.e. raw / 1e18).
pub fn eta_to_liquidation_secs(hf: f64, borrow_rate_per_sec: f64) -> Option<f64> {
    if !hf.is_finite()
        || !borrow_rate_per_sec.is_finite()
        || borrow_rate_per_sec <= 0.0
        || hf < 1.0
    {
        return None;
    }
    if hf == 1.0 {
        return Some(0.0);
    }
    Some(hf.ln() / borrow_rate_per_sec)
}

impl AccruedMarket {
    pub fn decode(results: &[Call3Result]) -> Result<Self> {
        ensure!(results.len() == 3 && results.iter().all(|r| r.success),
            "Morpho accrual, market or oracle call failed");
        let market = &results[1].return_data;
        let price = &results[2].return_data;
        ensure!(market.len() == 192 && price.len() == 32, "invalid market or price");
        let price = U256::from_be_slice(price);
        ensure!(price != U256::ZERO, "zero oracle price");
        let mut market_raw = [0u8; 192];
        market_raw.copy_from_slice(market);
        Ok(Self {
            assets: read_u128_word(market, 64)?,
            shares: read_u128_word(market, 96)?,
            price,
            market_raw,
        })
    }

    pub fn market_raw(&self) -> &[u8; 192] {
        &self.market_raw
    }

    /// Returns raw debt, collateral value in loan units and HF. Keep the exact
    /// side of the boundary even when two adjacent integers round to one f64.
    pub fn health(&self, pos: &DecodedMorphoPosition, lltv: u128) -> Result<(f64, f64, f64)> {
        ensure!(pos.borrow_shares_raw > 0 && pos.borrow_shares_raw <= self.shares,
            "invalid borrow shares");
        let numerator = U256::from(pos.borrow_shares_raw)
            .wrapping_mul(&U256::from(self.assets).wrapping_add(&U256::ONE));
        // SharesMathLib.toAssetsUp: one virtual asset and one million virtual shares.
        let denominator = U256::from(self.shares).wrapping_add(&U256::from(1_000_000u64));
        let (whole, remainder) = numerator.div_rem(&NonZero::new(denominator).unwrap());
        let debt = if remainder == U256::ZERO { whole } else { whole.wrapping_add(&U256::ONE) };

        let collateral = mul_down(U256::from(pos.collateral_raw), self.price, 10u128.pow(36))?;
        let limit = mul_down(collateral, U256::from(lltv), 10u128.pow(18))?;
        let amount = u256_word_to_f64(&debt.to_be_bytes(), 0)?;
        let value = u256_word_to_f64(&collateral.to_be_bytes(), 0)?;
        let ratio = u256_word_to_f64(&limit.to_be_bytes(), 0)? / amount;
        let hf = if limit < debt {
            ratio.min(f64::from_bits(1.0f64.to_bits() - 1))
        } else {
            ratio.max(1.0)
        };
        Ok((amount, value, hf))
    }
}

fn mul_down(a: U256, b: U256, divisor: u128) -> Result<U256> {
    let product = Option::<U256>::from(a.checked_mul(&b)).context("Morpho product overflow")?;
    Ok(product.wrapping_div(&U256::from(divisor)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::decode_morpho_position;

    fn position(shares: u128, collateral: u128) -> DecodedMorphoPosition {
        let raw = [encode_u256_u128(0), encode_u256_u128(shares), encode_u256_u128(collateral)].concat();
        decode_morpho_position(&raw).unwrap()
    }

    #[test]
    fn virtual_shares_and_rounding_match_health_boundary() {
        let wad = 10u128.pow(18);
        let market = AccruedMarket { assets: 100, shares: 1_000_000, price: U256::from(wad * wad), market_raw: [0; 192] };
        // 101 * 1,000,000 / 2,000,000 rounds up to 51.
        let (debt, _, hf) = market.health(&position(1_000_000, 101), wad / 2).unwrap();
        assert_eq!(debt, 51.0);
        assert!(hf < 1.0);
        assert_eq!(market.health(&position(1_000_000, 102), wad / 2).unwrap().2, 1.0);
    }

    #[test]
    fn one_raw_unit_shortfall_survives_float_conversion() {
        let assets = 10u128.pow(22);
        let shares = assets * 1_000_000;
        let market = AccruedMarket { assets, shares, price: U256::from(10u128.pow(36)), market_raw: [0; 192] };
        let hf = |c| market.health(&position(shares, c), 500_000_000_000_000_000).unwrap().2;
        assert_eq!(hf(assets * 2), 1.0);
        assert!(hf(assets * 2 - 1) < 1.0);
    }

    #[test]
    fn interest_eta_predicts_high_apr_crossing() {
        // 346.27% APR -> ~1.098e-7 per second: 0.001% headroom (HF=1.00001) crosses in ~91s
        let rate = 109_800_478_456f64 / 1e18;
        let eta = eta_to_liquidation_secs(1.00001, rate).unwrap();
        assert!(eta > 85.0 && eta < 96.0, "unexpected eta={eta}");
        assert_eq!(eta_to_liquidation_secs(1.0, rate), Some(0.0));
        assert_eq!(eta_to_liquidation_secs(0.9999, rate), None);
        assert_eq!(eta_to_liquidation_secs(1.01, 0.0), None);
    }

    #[test]
    fn failed_accrual_cannot_be_used_as_a_fresh_market() {
        let mut results = vec![Call3Result { success: true, return_data: vec![] }; 3];
        results[1].return_data = vec![0; 192];
        results[2].return_data = encode_u256_u128(1).to_vec();
        assert!(AccruedMarket::decode(&results).is_ok());
        results[0].success = false;
        assert!(AccruedMarket::decode(&results).is_err());
    }
}
