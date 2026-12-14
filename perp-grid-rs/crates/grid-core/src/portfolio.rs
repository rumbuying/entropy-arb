use crate::types::{AccountSnapshot, GridDirection, GridRecord, GridStatus, PortfolioRiskSummary};

/// Compute Passivbot-style Portfolio Total Wallet Exposure (TWE) & correlated stress test
/// across all live positions and active grids sharing a single cross-margin venue account.
pub fn evaluate_portfolio_risk(
    account: &AccountSnapshot,
    active_grids: &[&GridRecord],
    max_venue_twe: f64,
    min_free_margin_ratio: f64,
) -> PortfolioRiskSummary {
    let equity = account.equity_usd.max(0.0);
    let free = account.free_margin_usd.max(0.0);
    let free_ratio = if equity > 1e-6 { free / equity } else { 1.0 };

    let mut gross_long = 0.0;
    let mut gross_short = 0.0;
    for pos in account.positions.values() {
        let px = if pos.mark_price > 0.0 {
            pos.mark_price
        } else {
            pos.entry_price
        };
        let ntl = pos.qty.abs() * px;
        if pos.qty > 0.0 {
            gross_long += ntl;
        } else if pos.qty < 0.0 {
            gross_short += ntl;
        }
    }
    let net_delta = gross_long - gross_short;
    let max_side = gross_long.max(gross_short);
    let twe_ratio = if equity > 1e-6 { max_side / equity } else { 0.0 };

    // Worst-case TWE if every active grid on this venue fills to full planned notional
    let mut worst_long = gross_long;
    let mut worst_short = gross_short;
    for g in active_grids {
        if g.status == GridStatus::Stopped || g.status == GridStatus::Paused {
            continue;
        }
        let mid = (g.config.lower_price + g.config.upper_price) * 0.5;
        let max_grid_ntl = g.effective_qty_per_grid * (g.config.grid_count as f64) * mid;
        let held_ntl = account
            .positions
            .get(&g.config.symbol)
            .map(|p| {
                let px = if p.mark_price > 0.0 { p.mark_price } else { p.entry_price };
                p.qty.abs() * px
            })
            .unwrap_or(0.0);
        let add_ntl = (max_grid_ntl - held_ntl).max(0.0);
        match g.config.direction {
            GridDirection::Long => worst_long += add_ntl,
            GridDirection::Short => worst_short += add_ntl,
            GridDirection::Neutral => {
                worst_long += add_ntl * 0.55;
                worst_short += add_ntl * 0.55;
            }
        }
    }
    let worst_case_twe_ratio = if equity > 1e-6 {
        worst_long.max(worst_short) / equity
    } else {
        0.0
    };

    // Correlated adverse shock stress test (-15% and -25% against dominant net exposure)
    let adverse_exposure = net_delta.abs();
    let stress_15 = (equity - adverse_exposure * 0.15).max(0.0);
    let stress_25 = (equity - adverse_exposure * 0.25).max(0.0);

    let mut entries_blocked = false;
    let mut block_reason = None;
    if equity > 1.0 && twe_ratio > max_venue_twe {
        entries_blocked = true;
        block_reason = Some(format!(
            "portfolio TWE {:.2}x > limit {:.2}x (reduce-only protection)",
            twe_ratio, max_venue_twe
        ));
    } else if equity > 1.0 && free_ratio < min_free_margin_ratio && max_side > 1.0 {
        entries_blocked = true;
        block_reason = Some(format!(
            "portfolio free margin {:.1}% < {:.1}% safety floor",
            free_ratio * 100.0,
            min_free_margin_ratio * 100.0
        ));
    }

    let risk_level = if entries_blocked || stress_25 < equity * 0.25 {
        "danger".to_string()
    } else if twe_ratio > max_venue_twe * 0.65 || worst_case_twe_ratio > max_venue_twe * 1.15 || free_ratio < 0.35 {
        "warn".to_string()
    } else {
        "safe".to_string()
    };

    PortfolioRiskSummary {
        venue: account.venue,
        equity_usd: equity,
        free_margin_usd: free,
        free_margin_ratio: free_ratio,
        gross_long_notional_usd: gross_long,
        gross_short_notional_usd: gross_short,
        net_delta_notional_usd: net_delta,
        twe_ratio,
        worst_case_twe_ratio,
        stress_15pct_equity_usd: stress_15,
        stress_25pct_equity_usd: stress_25,
        risk_level,
        entries_blocked,
        block_reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{PositionSnapshot, VenueId};
    use std::collections::HashMap;

    #[test]
    fn test_portfolio_twe_and_stress_guard() {
        let mut positions = HashMap::new();
        positions.insert(
            "HYPE-USD".into(),
            PositionSnapshot {
                symbol: "HYPE-USD".into(),
                qty: 5.0768,
                entry_price: 73.81,
                mark_price: 61.4,
                unrealized_pnl: -63.0,
                liquidation_price: None,
                leverage: Some(10.0),
            },
        );
        let acct = AccountSnapshot {
            venue: VenueId::Bulk,
            equity_usd: 486.8,
            free_margin_usd: 455.6,
            margin_used_usd: 31.2,
            positions,
            ts_ms: 1,
        };
        let risk = evaluate_portfolio_risk(&acct, &[], 4.0, 0.20);
        assert!(!risk.entries_blocked);
        assert_eq!(risk.risk_level, "safe");
        assert!(risk.twe_ratio < 0.70);
        assert!(risk.stress_25pct_equity_usd > 400.0);

        // High leverage over-exposed scenario triggers automatic reduce-only protection
        let mut risky_pos = HashMap::new();
        risky_pos.insert(
            "BTC-USD".into(),
            PositionSnapshot {
                symbol: "BTC-USD".into(),
                qty: 0.05,
                entry_price: 50_000.0,
                mark_price: 50_000.0,
                unrealized_pnl: 0.0,
                liquidation_price: Some(41_000.0),
                leverage: Some(10.0),
            },
        );
        let acct2 = AccountSnapshot {
            venue: VenueId::Bulk,
            equity_usd: 500.0,
            free_margin_usd: 100.0,
            margin_used_usd: 400.0,
            positions: risky_pos,
            ts_ms: 2,
        };
        let risk2 = evaluate_portfolio_risk(&acct2, &[], 4.0, 0.20);
        assert!(risk2.entries_blocked);
        assert_eq!(risk2.risk_level, "danger");
        assert!((risk2.twe_ratio - 5.0).abs() < 1e-6);
    }
}
