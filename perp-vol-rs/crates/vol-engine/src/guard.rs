use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use vol_core::{
    canonical_symbol, now_ms, AccountSnapshot, CyclePhase, CycleRecord, ExchangeOrder,
    ForeignOccupancy, VenueId,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GlobalRiskConfig {
    /// Refuse new entries if any participating venue free_margin_ratio falls below this.
    pub min_free_margin_open_ratio: f64,
    /// Emergency flatten vol-owned cycles if any participating venue free_margin_ratio falls below this.
    pub emergency_free_margin_ratio: f64,
    /// Global daily net loss cap across all vol tasks (USD).
    pub max_global_daily_burn_usd: f64,
    /// Static exclusion pairs "(venue, canonical_symbol)" owned by perp-arb-rs or perp-grid-rs.
    pub static_exclusions: Vec<(VenueId, String)>,
    /// Dry-run mode: never sends live place/cancel requests when true.
    pub dry_run: bool,
}

impl Default for GlobalRiskConfig {
    fn default() -> Self {
        Self {
            min_free_margin_open_ratio: 0.30,
            emergency_free_margin_ratio: 0.22,
            max_global_daily_burn_usd: 35.0,
            static_exclusions: vec![
                // Live perp-grid-rs symbols
                (VenueId::Bulk, "BTC".into()),
                (VenueId::Bulk, "HYPE".into()),
                // Live perp-arb-rs Mode B US Equities
                (VenueId::Arcus, "NVDA".into()),
                (VenueId::Arcus, "AAPL".into()),
                (VenueId::Arcus, "GOOGL".into()),
                (VenueId::Arcus, "SNDK".into()),
                (VenueId::Arcus, "MU".into()),
                (VenueId::LighterRh, "NVDA".into()),
                (VenueId::LighterRh, "AAPL".into()),
                (VenueId::LighterRh, "GOOGL".into()),
                (VenueId::LighterRh, "SNDK".into()),
                (VenueId::LighterRh, "MU".into()),
            ],
            dry_run: true,
        }
    }
}

/// Shared-account safety guard ensuring `perp-vol-rs` NEVER collides with `perp-arb-rs` or `perp-grid-rs`.
#[derive(Debug, Default)]
pub struct SharedAccountGuard {
    static_exclusions: HashSet<(VenueId, String)>,
    /// Live foreign occupancy detected via exchange REST reconciliation.
    foreign_occupancy: HashMap<(VenueId, String), ForeignOccupancy>,
    /// Active vol-engine symbol leases: (venue, symbol) -> task_id
    vol_leases: HashMap<(VenueId, String), String>,
}

impl SharedAccountGuard {
    pub fn new(exclusions: &[(VenueId, String)]) -> Self {
        let mut set = HashSet::new();
        for (v, s) in exclusions {
            set.insert((*v, canonical_symbol(s)));
        }
        Self {
            static_exclusions: set,
            foreign_occupancy: HashMap::new(),
            vol_leases: HashMap::new(),
        }
    }

    /// Recompute foreign occupancy on `venue` by subtracting `vol_owned_positions` and `vol_owned_order_ids`
    /// from the authoritative exchange snapshot.
    pub fn update_venue_snapshot(
        &mut self,
        venue: VenueId,
        snapshot: &AccountSnapshot,
        open_orders: &[ExchangeOrder],
        mark_prices: &HashMap<String, f64>,
        vol_owned_pos: &HashMap<(VenueId, String), f64>,
        vol_owned_order_ids: &HashSet<String>,
        vol_owned_cloids: &HashSet<String>,
    ) {
        // Clear old entries for this venue before re-evaluating
        self.foreign_occupancy.retain(|(v, _), _| *v != venue);
        let ts = now_ms();

        let mut sym_set: HashSet<String> = HashSet::new();
        for p in &snapshot.positions {
            sym_set.insert(canonical_symbol(&p.symbol));
        }
        for o in open_orders {
            sym_set.insert(canonical_symbol(&o.symbol));
        }

        for sym in sym_set {
            let ex_pos = snapshot
                .positions
                .iter()
                .find(|p| canonical_symbol(&p.symbol) == sym)
                .map(|p| p.qty)
                .unwrap_or(0.0);
            let own_pos = vol_owned_pos.get(&(venue, sym.clone())).copied().unwrap_or(0.0);
            let foreign_pos = ex_pos - own_pos;

            let foreign_orders = open_orders
                .iter()
                .filter(|o| {
                    canonical_symbol(&o.symbol) == sym
                        && !vol_owned_order_ids.contains(&o.order_id)
                        && !o
                            .client_order_id
                            .as_ref()
                            .map(|c| vol_owned_cloids.contains(c))
                            .unwrap_or(false)
                })
                .count();

            // Consider residual > $2.50 notional as active foreign position (ignores sub-$2 historical dust when 0 open orders)
            let snap_mark = snapshot
                .positions
                .iter()
                .find(|p| canonical_symbol(&p.symbol) == sym)
                .map(|p| if p.mark_price > 0.0 { p.mark_price } else { p.entry_price })
                .unwrap_or(0.0);
            let mark = if snap_mark > 0.0 {
                snap_mark
            } else {
                mark_prices.get(&sym).copied().unwrap_or(0.0)
            };
            let foreign_notional = foreign_pos.abs() * mark;
            let has_foreign_pos =
                foreign_pos.abs() > 1e-6 && (mark <= 0.0 || foreign_notional >= 2.5);

            if has_foreign_pos || foreign_orders > 0 {
                let reason = match (has_foreign_pos, foreign_orders > 0) {
                    (true, true) => format!(
                        "foreign_pos({:+.4}) & {} foreign_orders",
                        foreign_pos, foreign_orders
                    ),
                    (true, false) => format!("foreign_pos({:+.4})", foreign_pos),
                    (false, true) => format!("{} foreign_orders", foreign_orders),
                    (false, false) => String::new(),
                };
                self.foreign_occupancy.insert(
                    (venue, sym.clone()),
                    ForeignOccupancy {
                        venue,
                        symbol: sym,
                        foreign_pos_qty: if has_foreign_pos { foreign_pos } else { 0.0 },
                        foreign_open_orders: foreign_orders,
                        reason,
                        updated_ts_ms: ts,
                    },
                );
            }
        }
    }

    pub fn set_vol_leases(&mut self, leases: HashMap<(VenueId, String), String>) {
        self.vol_leases = leases;
    }

    /// Return last known foreign position qty on `(venue, symbol)` (0.0 if none).
    pub fn foreign_pos_qty(&self, venue: VenueId, symbol: &str) -> f64 {
        self.foreign_occupancy
            .get(&(venue, canonical_symbol(symbol)))
            .map(|f| f.foreign_pos_qty)
            .unwrap_or(0.0)
    }

    /// Check whether `(primary, hedge, symbol)` is safe for `task_id` to start a new cycle.
    pub fn check_pair_conflict(
        &self,
        task_id: &str,
        primary: VenueId,
        hedge: VenueId,
        symbol: &str,
    ) -> Option<String> {
        let sym = canonical_symbol(symbol);
        for v in [primary, hedge] {
            if self.static_exclusions.contains(&(v, sym.clone())) {
                return Some(format!("static_excluded({v}:{sym})"));
            }
            if let Some(occ) = self.foreign_occupancy.get(&(v, sym.clone())) {
                return Some(format!("foreign_occupied({v}:{sym}: {})", occ.reason));
            }
            if let Some(owner) = self.vol_leases.get(&(v, sym.clone())) {
                if owner != task_id {
                    return Some(format!("vol_leased({v}:{sym} by {owner})"));
                }
            }
        }
        None
    }

    pub fn list_conflicts(&self) -> Vec<ForeignOccupancy> {
        let mut out: Vec<ForeignOccupancy> = self.foreign_occupancy.values().cloned().collect();
        for (v, s) in &self.static_exclusions {
            if !self.foreign_occupancy.contains_key(&(*v, s.clone())) {
                out.push(ForeignOccupancy {
                    venue: *v,
                    symbol: s.clone(),
                    foreign_pos_qty: 0.0,
                    foreign_open_orders: 0,
                    reason: "static_exclusion (arb/grid reserved)".into(),
                    updated_ts_ms: now_ms(),
                });
            }
        }
        out.sort_by(|a, b| {
            a.venue
                .as_str()
                .cmp(b.venue.as_str())
                .then_with(|| a.symbol.cmp(&b.symbol))
        });
        out
    }
}

/// Evaluate rolling wear (bps) across the most recent settled cycles up to `window_usd` target volume.
/// Returns `(accumulated_vol_usd, wear_bps, cpm_usd_per_m, sample_cycles)`.
pub fn evaluate_rolling_wear(
    recent_cycles_desc: &[CycleRecord],
    window_usd: f64,
) -> (f64, f64, f64, usize) {
    let mut vol = 0.0;
    let mut net_pnl = 0.0;
    let mut count = 0usize;
    for c in recent_cycles_desc {
        if c.phase != CyclePhase::Settled || c.target_volume_usd <= 1e-6 {
            continue;
        }
        vol += c.target_volume_usd;
        net_pnl += c.net_pnl_usd;
        count += 1;
        if vol >= window_usd {
            break;
        }
    }
    if vol <= 1e-6 {
        return (0.0, 0.0, 0.0, 0);
    }
    let wear_bps = (-net_pnl / vol) * 10_000.0;
    (vol, wear_bps, wear_bps * 100.0, count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vol_core::{PositionSnapshot, Side};

    #[test]
    fn shared_guard_detects_foreign_positions_and_orders() {
        let mut g = SharedAccountGuard::new(&[(VenueId::Bulk, "BTC".into())]);
        let snap = AccountSnapshot {
            venue: VenueId::Bulk,
            equity_usd: 1000.0,
            free_margin_usd: 800.0,
            margin_used_usd: 200.0,
            positions: vec![
                PositionSnapshot {
                    venue: VenueId::Bulk,
                    symbol: "HYPE".into(),
                    qty: 5.0,
                    entry_price: 75.0,
                    mark_price: 75.0,
                    unrealized_pnl: 0.0,
                    liq_price: None,
                    leverage: 10.0,
                },
                PositionSnapshot {
                    venue: VenueId::Bulk,
                    symbol: "ETH".into(),
                    qty: 0.1,
                    entry_price: 3000.0,
                    mark_price: 3000.0,
                    unrealized_pnl: 0.0,
                    liq_price: None,
                    leverage: 5.0,
                },
            ],
            ts_ms: now_ms(),
        };
        let open_orders = vec![ExchangeOrder {
            venue: VenueId::Bulk,
            symbol: "SOL".into(),
            order_id: "foreign_ord_1".into(),
            client_order_id: None,
            side: Side::Buy,
            price: 180.0,
            qty: 1.0,
            filled_qty: 0.0,
            reduce_only: false,
            status: "open".into(),
            ts_ms: now_ms(),
        }];
        let mut own_pos = HashMap::new();
        own_pos.insert((VenueId::Bulk, "ETH".into()), 0.1);
        g.update_venue_snapshot(
            VenueId::Bulk,
            &snap,
            &open_orders,
            &HashMap::new(),
            &own_pos,
            &HashSet::new(),
            &HashSet::new(),
        );

        assert!(g
            .check_pair_conflict("t1", VenueId::Bulk, VenueId::Arcus, "BTC")
            .is_some());
        assert!(g
            .check_pair_conflict("t1", VenueId::Bulk, VenueId::Arcus, "HYPE")
            .is_some());
        assert!(g
            .check_pair_conflict("t1", VenueId::Bulk, VenueId::Arcus, "SOL")
            .is_some());
        // ETH position is 100% owned by vol-engine -> no foreign conflict!
        assert!(g
            .check_pair_conflict("t1", VenueId::Bulk, VenueId::Arcus, "ETH")
            .is_none());
    }
}
