use crate::abi::DecodedAaveAccountData;
use crate::config::LendingConfig;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum LiquidationStatus {
    #[serde(rename = "B_LIQ_READY")]
    Ready,
    #[serde(rename = "B_LIQ_WATCH")]
    Watch,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiquidationCandidate {
    pub protocol: String,
    pub borrower: String,
    pub block_number: u64,
    pub status: LiquidationStatus,
    pub collateral_usd: f64,
    pub debt_usd: f64,
    pub health_factor: f64,
    /// Estimated HF if collateral drops by 1% (quick stress sensitivity)
    pub hf_minus_1pct: f64,
    /// Conservative close factor (50% normal, 100% if HF < 0.95 or debt < $2000 per Aave V3)
    pub close_factor: f64,
    pub seizable_debt_usd: f64,
    pub est_net_profit_usd: f64,
}

/// Evaluates an Aave V3 (`HyperLend` / `HypurrFi`) borrower position for Track B liquidation readiness.
pub fn evaluate_aave_borrower(
    protocol: &str,
    borrower: &str,
    block_number: u64,
    flashloan_fee_bps: f64,
    acct: &DecodedAaveAccountData,
    cfg: &LendingConfig,
) -> Option<LiquidationCandidate> {
    if acct.total_debt_usd < cfg.min_debt_usd || !acct.health_factor.is_finite() {
        return None;
    }
    if acct.health_factor >= cfg.hf_watch_threshold {
        return None;
    }

    let status = if acct.health_factor < cfg.hf_liq_threshold {
        LiquidationStatus::Ready
    } else {
        LiquidationStatus::Watch
    };

    // Aave V3 close factor rule: 100% if HF < 0.95 or small debt (< $2,000), otherwise 50%
    let close_factor = if acct.health_factor < 0.95 || acct.total_debt_usd < 2000.0 {
        1.0
    } else {
        0.5
    };
    let seizable_debt_usd = acct.total_debt_usd * close_factor;

    // Net profit = seizable_debt * (liq_bonus - flashloan_fee - dex_swap_slippage) - gas
    let net_edge_bps =
        cfg.default_liq_bonus_bps - flashloan_fee_bps - cfg.liq_swap_slippage_bps;
    let est_net_profit_usd = seizable_debt_usd * (net_edge_bps / 10_000.0) - cfg.liq_gas_usd;

    Some(LiquidationCandidate {
        protocol: protocol.to_string(),
        borrower: borrower.to_lowercase(),
        block_number,
        status,
        collateral_usd: acct.total_collateral_usd,
        debt_usd: acct.total_debt_usd,
        health_factor: acct.health_factor,
        hf_minus_1pct: acct.health_factor * 0.99,
        close_factor,
        seizable_debt_usd,
        est_net_profit_usd,
    })
}

/// Morpho Blue dynamic Liquidation Incentive Factor bonus (in bps):
/// `LIF = min(1.15, 1 / (1 - 0.3 * (1 - lltv)))`, bonus_bps = `(LIF - 1) * 10_000`.
/// Examples: LLTV 86% -> 438.4bp, LLTV 77% -> 741.1bp, LLTV 91.5% -> 261.7bp, LLTV 62.5% -> 1267.6bp.
pub fn morpho_lif_bonus_bps(lltv: f64) -> f64 {
    if !lltv.is_finite() || lltv <= 0.0 || lltv >= 1.0 {
        return 438.0;
    }
    let denom = 1.0 - 0.3 * (1.0 - lltv);
    if denom <= 1e-6 {
        return 1500.0;
    }
    let lif = (1.0 / denom).min(1.15);
    (lif - 1.0) * 10_000.0
}

/// Evaluates a Morpho Blue (`Felix`) borrower position using exact Morpho LIF bonus,
/// 100% close factor, and native 0bp callback flash-liquidation economics.
#[allow(clippy::too_many_arguments)]
pub fn evaluate_morpho_borrower(
    protocol: &str,
    borrower: &str,
    block_number: u64,
    lltv: f64,
    flashloan_fee_bps: f64,
    collateral_usd: f64,
    debt_usd: f64,
    health_factor: f64,
    cfg: &LendingConfig,
) -> Option<LiquidationCandidate> {
    if debt_usd < cfg.min_debt_usd || !health_factor.is_finite() {
        return None;
    }
    if health_factor >= cfg.hf_watch_threshold {
        return None;
    }
    let status = if health_factor < cfg.hf_liq_threshold {
        LiquidationStatus::Ready
    } else {
        LiquidationStatus::Watch
    };
    let close_factor = 1.0; // Morpho Blue permits 100% liquidation in a single call
    let seizable_debt_usd = debt_usd;
    let bonus_bps = morpho_lif_bonus_bps(lltv);
    let net_edge_bps = bonus_bps - flashloan_fee_bps - cfg.liq_swap_slippage_bps;
    let est_net_profit_usd = seizable_debt_usd * (net_edge_bps / 10_000.0) - cfg.liq_gas_usd;

    Some(LiquidationCandidate {
        protocol: protocol.to_string(),
        borrower: borrower.to_lowercase(),
        block_number,
        status,
        collateral_usd,
        debt_usd,
        health_factor,
        hf_minus_1pct: health_factor * 0.99,
        close_factor,
        seizable_debt_usd,
        est_net_profit_usd,
    })
}

/// Conservative off-chain estimate of Morpho Blue's pending `_accrueInterest()` between
/// `last_update_ts` and `now_ts` (zero extra RPC calls!).
/// Uses utilization-tiered AdaptiveCurveIRM APR bounds so low-activity markets that haven't
/// been touched for hours don't silently cross `HF < 1.0` ahead of our static storage read.
pub fn accrue_morpho_borrow_assets(
    total_borrow_assets: f64,
    total_supply_assets: f64,
    last_update_ts: u64,
    now_ts: u64,
) -> f64 {
    if !(total_borrow_assets > 0.0 && total_borrow_assets.is_finite())
        || last_update_ts == 0
        || now_ts <= last_update_ts
    {
        return total_borrow_assets;
    }
    let elapsed_secs = now_ts.saturating_sub(last_update_ts).min(30 * 86_400) as f64;
    let util = if total_supply_assets > 0.0 {
        (total_borrow_assets / total_supply_assets).clamp(0.0, 1.0)
    } else {
        0.85
    };
    // Conservative Morpho AdaptiveCurveIRM APR envelope:
    // <= 80% util: 4% | 80-90%: 4%->10% | 90-95%: 10%->24% | >95%: 24%->40%
    let est_apr = if util <= 0.80 {
        0.04
    } else if util <= 0.90 {
        0.04 + ((util - 0.80) / 0.10) * 0.06
    } else if util <= 0.95 {
        0.10 + ((util - 0.90) / 0.05) * 0.14
    } else {
        0.24 + ((util - 0.95) / 0.05) * 0.16
    };
    total_borrow_assets * (1.0 + est_apr * (elapsed_secs / 31_536_000.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_lending_cfg() -> LendingConfig {
        LendingConfig {
            enabled: true,
            logs_block_span: 450,
            logs_poll_interval_secs: 15,
            max_backfill_blocks: 120_000,
            hf_poll_interval_secs: 20,
            oracle_shock_trigger_pct: 0.4,
            min_debt_usd: 100.0,
            hf_watch_threshold: 1.15,
            hf_liq_threshold: 1.0,
            default_liq_bonus_bps: 500.0,
            liq_swap_slippage_bps: 25.0,
            liq_gas_usd: 0.05,
            logs_safe_head_lag: 12,
            prune_zero_debt: false,
            morpho_gql_interval_secs: 0,
            protocols: vec![],
        }
    }

    #[test]
    fn test_liquidation_ready_and_watch() {
        let cfg = test_lending_cfg();
        let ready = DecodedAaveAccountData {
            total_collateral_usd: 5000.0,
            total_debt_usd: 4200.0,
            available_borrows_usd: 0.0,
            current_liq_threshold_bps: 8250.0,
            ltv_bps: 8000.0,
            health_factor: 0.982,
        };
        let c = evaluate_aave_borrower("HyperLend", "0xabc", 10, 4.0, &ready, &cfg).unwrap();
        assert_eq!(c.status, LiquidationStatus::Ready);
        assert_eq!(c.close_factor, 0.5);
        assert!((c.seizable_debt_usd - 2100.0).abs() < 1e-6);
        // 2100 * (500 - 4 - 25) / 10000 - 0.05 = 2100 * 0.0471 - 0.05 = $98.86
        assert!((c.est_net_profit_usd - 98.86).abs() < 0.1);

        let healthy = DecodedAaveAccountData {
            health_factor: 1.50,
            ..ready
        };
        assert!(evaluate_aave_borrower("HyperLend", "0xdef", 10, 4.0, &healthy, &cfg).is_none());
    }

    #[test]
    fn test_morpho_lif_bonus_and_evaluation() {
        let cfg = test_lending_cfg();
        // LLTV 86% -> LIF = 1 / (1 - 0.3 * 0.14) = 1.04384 -> 438.4bp
        assert!((morpho_lif_bonus_bps(0.86) - 438.41).abs() < 0.2);
        // LLTV 77% -> LIF = 1 / (1 - 0.3 * 0.23) = 1.07411 -> 741.1bp
        assert!((morpho_lif_bonus_bps(0.77) - 741.14).abs() < 0.2);
        // LLTV 91.5% -> 261.6bp
        assert!((morpho_lif_bonus_bps(0.915) - 261.61).abs() < 0.2);

        let c = evaluate_morpho_borrower(
            "Felix(kHYPE/USDC)",
            "0x1234",
            100,
            0.77,
            0.0,
            12_000.0,
            10_000.0,
            0.96,
            &cfg,
        )
        .unwrap();
        assert_eq!(c.status, LiquidationStatus::Ready);
        assert_eq!(c.close_factor, 1.0);
        // 10000 * (741.14 - 0 - 25) / 10000 - 0.05 = $716.09
        assert!((c.est_net_profit_usd - 716.09).abs() < 0.5);
    }

    #[test]
    fn test_morpho_accrued_interest_boundary() {
        // 92% utilization market untouched for 12 hours -> est APR ~15.6% -> ~2.1bp accrued
        let raw_borrow = 1_000_000.0;
        let supply = 1_086_956.0; // ~92% util
        let accrued = accrue_morpho_borrow_assets(raw_borrow, supply, 1_700_000_000, 1_700_043_200);
        assert!(accrued > raw_borrow * 1.00018 && accrued < raw_borrow * 1.00030, "got {}", accrued);
        // Zero elapsed -> unchanged
        assert_eq!(accrue_morpho_borrow_assets(raw_borrow, supply, 100, 100), raw_borrow);
    }
}
