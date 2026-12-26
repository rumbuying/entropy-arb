//! The dashboard publishes the same CST opening balances and ledger adjustments
//! it uses for the daily statement. The engine computes PnL on its own live balances.
use crate::risk::VenueAccountState;
use arb_core::VenueId;
use serde::Deserialize;
use std::{collections::HashMap, path::Path};

#[derive(Debug, Deserialize, Default)]
pub(crate) struct DayBasis {
    pub date: String,
    open_venues: HashMap<String, f64>,
    #[serde(default)]
    venue_deposits: HashMap<String, f64>,
}

impl DayBasis {
    pub fn read(dir: &str, date: &str) -> Option<Self> {
        let file = std::fs::read(Path::new(dir).join("daily_risk_basis.json")).ok()?;
        let basis: Self = serde_json::from_slice(&file).ok()?;
        (basis.date == date && !basis.open_venues.is_empty()
            && basis.open_venues.values().all(|v| v.is_finite())
            && basis.venue_deposits.values().all(|v| v.is_finite()))
            .then_some(basis)
    }

    fn pools(accounts: &HashMap<VenueId, VenueAccountState>) -> HashMap<String, f64> {
        let mut pools = HashMap::new();
        for (&venue, account) in accounts {
            let name = if venue.is_hl_unified() {
                VenueId::EntropyIo.as_str()
            } else {
                venue.as_str()
            };
            // A successful read of an HL subaccount alone is not a Spot balance.
            if venue.is_hl_unified() && !accounts.contains_key(&VenueId::EntropyIo) {
                continue;
            }
            *pools.entry(name.to_owned()).or_default() += account.isolated_equity_usd;
        }
        pools
    }

    pub fn refresh(
        &mut self,
        date: String,
        reference: Option<Self>,
        accounts: &HashMap<VenueId, VenueAccountState>,
    ) -> bool {
        let rollover = self.date != date;
        if rollover {
            *self = Self { date, ..Self::default() };
        }
        // Replace, never accumulate, the ledger totals. A missing file within a
        // day must not erase previously confirmed transfers.
        if let Some(basis) = reference.filter(|r| r.date == self.date) {
            // A newly funded pool without an opening balance is seeded at
            // first observation. Do not subtract its initial funding twice.
            self.venue_deposits = basis.venue_deposits.into_iter()
                .filter(|(k, _)| basis.open_venues.contains_key(k))
                .collect();
            self.open_venues.extend(basis.open_venues);
        }
        for (pool, value) in Self::pools(accounts) {
            if value.is_finite() && value > 0.0 {
                self.open_venues.entry(pool).or_insert(value);
            }
        }
        rollover
    }

    pub fn pnl(&self, accounts: &HashMap<VenueId, VenueAccountState>) -> f64 {
        Self::pools(accounts).into_iter().filter_map(|(pool, value)| {
            let opening = self.open_venues.get(&pool)?;
            Some(value - opening - self.venue_deposits.get(&pool).copied().unwrap_or_default())
        }).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_transfers_hl_pool_missing_venues_and_midnight() {
        let mut day = DayBasis::default();
        let account = |v| VenueAccountState { isolated_equity_usd: v, ..Default::default() };
        let mut accounts = HashMap::from([
            (VenueId::Backpack, account(158.0)),
            (VenueId::EntropyIo, account(950.0)),
            (VenueId::HlMain, account(40.0)),
            (VenueId::HlXyz, account(10.0)),
        ]);
        let reference = || serde_json::from_str(r#"{"date":"2026-12-25",
            "open_venues":{"backpack":20,"entropy-io":1000,"arcus":600},
            "venue_deposits":{"backpack":141.6}}"#).unwrap();
        for basis in [Some(reference()), Some(reference()), None] {
            day.refresh("2026-12-25".into(), basis, &accounts);
            assert!((day.pnl(&accounts) + 3.6).abs() < 1e-6);
        }
        accounts.insert(VenueId::Arcus, account(565.0));
        assert!(day.pnl(&accounts) < -35.0);
        accounts.insert(VenueId::Arcus, account(530.0));
        day.venue_deposits.insert("arcus".into(), -35.0);
        assert!((day.pnl(&accounts) + 38.6).abs() < 1e-6);
        assert!(day.refresh("2026-12-26".into(), Some(reference()), &accounts));
        assert_eq!(day.pnl(&accounts), 0.0);
    }
}
