use arb_core::{now_us, OrderStatus, Side, VenueId};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct QuoteSlotKey {
    pub venue: VenueId,
    pub symbol: String,
    pub side: Side,
}

#[derive(Debug, Clone)]
pub enum SlotState {
    Flat,
    PendingPlace {
        cloid: String,
        px: f64,
        qty: f64,
        ts_us: i64,
    },
    Resting {
        order_id: String,
        cloid: String,
        px: f64,
        qty: f64,
        remaining: f64,
        placed_ts_us: i64,
        last_modify_us: i64,
    },
    PendingModify {
        order_id: String,
        old_cloid: String,
        new_cloid: String,
        target_px: f64,
        target_qty: f64,
        ts_us: i64,
    },
    PendingCancel {
        order_id: String,
        cloid: String,
        ts_us: i64,
    },
}

/// Race-safe strongly-typed order slot manager (1 resting quote per `(venue, symbol, side)`).
#[derive(Debug, Default)]
pub struct OrderManager {
    slots: HashMap<QuoteSlotKey, SlotState>,
}

impl OrderManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, key: &QuoteSlotKey) -> SlotState {
        self.slots.get(key).cloned().unwrap_or(SlotState::Flat)
    }

    pub fn set(&mut self, key: QuoteSlotKey, state: SlotState) {
        if matches!(state, SlotState::Flat) {
            self.slots.remove(&key);
        } else {
            self.slots.insert(key, state);
        }
    }

    /// CAS completion for `PendingPlace`: only mutates slot if still awaiting `expected_cloid`.
    pub fn finish_place(&mut self, key: &QuoteSlotKey, expected_cloid: &str, next: SlotState) -> bool {
        let matched = matches!(
            self.slots.get(key),
            Some(SlotState::PendingPlace { cloid, .. }) if cloid == expected_cloid
        );
        if matched {
            self.set(key.clone(), next);
        }
        matched
    }

    /// CAS completion for `PendingCancel`: only mutates slot if still canceling `expected_order_id`.
    /// Prevents a slow HTTP cancel response from wiping a newer order placed after WS `CANCELED` already cleared the slot!
    pub fn finish_cancel(
        &mut self,
        key: &QuoteSlotKey,
        expected_order_id: &str,
        next: SlotState,
    ) -> bool {
        let matched = matches!(
            self.slots.get(key),
            Some(SlotState::PendingCancel { order_id, .. }) if order_id == expected_order_id
        );
        if matched {
            self.set(key.clone(), next);
        }
        matched
    }

    /// CAS completion for `PendingModify`: only mutates slot if still modifying `(expected_order_id, expected_new_cloid)`.
    pub fn finish_modify(
        &mut self,
        key: &QuoteSlotKey,
        expected_order_id: &str,
        expected_new_cloid: &str,
        next: SlotState,
    ) -> bool {
        let matched = matches!(
            self.slots.get(key),
            Some(SlotState::PendingModify { order_id, new_cloid, .. })
                if order_id == expected_order_id && new_cloid == expected_new_cloid
        );
        if matched {
            self.set(key.clone(), next);
        }
        matched
    }

    pub fn clear_venue(&mut self, venue: VenueId) {
        self.slots.retain(|k, _| k.venue != venue);
    }

    pub fn clear_symbol(&mut self, symbol: &str) {
        self.slots.retain(|k, _| k.symbol != symbol);
    }

    pub fn active_quotes_count(&self) -> usize {
        self.slots
            .values()
            .filter(|s| matches!(s, SlotState::Resting { .. }))
            .count()
    }

    pub fn tracked_order_ids(&self, venue: VenueId) -> HashSet<String> {
        let mut ids = HashSet::new();
        for (k, s) in &self.slots {
            if k.venue != venue {
                continue;
            }
            match s {
                SlotState::Resting { order_id, .. }
                | SlotState::PendingModify { order_id, .. }
                | SlotState::PendingCancel { order_id, .. } => {
                    if !order_id.is_empty() {
                        ids.insert(order_id.clone());
                    }
                }
                _ => {}
            }
        }
        ids
    }

    /// Reconcile a private WS fill against our tracked slot (safe even mid-modify/cancel!).
    pub fn on_fill(&mut self, venue: VenueId, symbol: &str, side: Side, order_id: &str, qty_delta: f64) {
        let key = QuoteSlotKey {
            venue,
            symbol: symbol.to_string(),
            side,
        };
        if let Some(slot) = self.slots.get_mut(&key) {
            match slot {
                SlotState::Resting {
                    order_id: oid,
                    remaining,
                    ..
                } if oid == order_id || order_id.is_empty() => {
                    *remaining = (*remaining - qty_delta).max(0.0);
                    if *remaining <= 1e-12 {
                        *slot = SlotState::Flat;
                    }
                }
                SlotState::PendingModify {
                    order_id: oid,
                    target_qty,
                    ..
                } if oid == order_id => {
                    *target_qty = (*target_qty - qty_delta).max(0.0);
                    if *target_qty <= 1e-12 {
                        *slot = SlotState::Flat;
                    }
                }
                _ => {}
            }
        }
        if matches!(self.slots.get(&key), Some(SlotState::Flat)) {
            self.slots.remove(&key);
        }
    }

    /// Reconcile a private WS order update against our tracked slot.
    pub fn on_order_update(
        &mut self,
        venue: VenueId,
        symbol: &str,
        side: Side,
        order_id: &str,
        cloid: &str,
        status: OrderStatus,
        orig_qty: f64,
        filled_qty: f64,
    ) {
        let key = QuoteSlotKey {
            venue,
            symbol: symbol.to_string(),
            side,
        };
        let mut remove = false;
        if let Some(slot) = self.slots.get_mut(&key) {
            match slot {
                SlotState::Resting {
                    order_id: oid,
                    cloid: cid,
                    remaining,
                    ..
                } if oid == order_id || (!cloid.is_empty() && cid == cloid) => {
                    if status.is_terminal() {
                        remove = true;
                    } else if orig_qty > 0.0 {
                        *remaining = (orig_qty - filled_qty).max(0.0);
                        if *remaining <= 1e-12 {
                            remove = true;
                        }
                    }
                }
                SlotState::PendingCancel {
                    order_id: oid,
                    cloid: cid,
                    ..
                } if (oid == order_id || (!cloid.is_empty() && cid == cloid)) && status.is_terminal() => {
                    remove = true;
                }
                _ => {}
            }
        }
        if remove {
            self.slots.remove(&key);
        }
    }

    /// Reclaim any stuck in-flight Pending* state older than `timeout_ms` (e.g. dropped network frame).
    pub fn expire_stuck(&mut self, timeout_ms: i64) -> usize {
        let now = now_us();
        let limit_us = timeout_ms * 1000;
        let mut cleared = 0usize;
        self.slots.retain(|_, s| {
            let stuck = match s {
                SlotState::PendingPlace { ts_us, .. }
                | SlotState::PendingModify { ts_us, .. }
                | SlotState::PendingCancel { ts_us, .. } => now - *ts_us > limit_us,
                _ => false,
            };
            if stuck {
                cleared += 1;
            }
            !stuck
        });
        cleared
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_oms_fill_mid_modify_clears_slot() {
        let mut oms = OrderManager::new();
        let k = QuoteSlotKey {
            venue: VenueId::Arcus,
            symbol: "SUI".into(),
            side: Side::Buy,
        };
        oms.set(
            k.clone(),
            SlotState::PendingModify {
                order_id: "o1".into(),
                old_cloid: "c1".into(),
                new_cloid: "c2".into(),
                target_px: 2.0,
                target_qty: 20.0,
                ts_us: now_us(),
            },
        );
        oms.on_fill(VenueId::Arcus, "SUI", Side::Buy, "o1", 20.0);
        assert!(matches!(oms.get(&k), SlotState::Flat));
    }

    #[test]
    fn test_cancel_http_return_cannot_wipe_newer_resting_order() {
        let mut oms = OrderManager::new();
        let k = QuoteSlotKey {
            venue: VenueId::Arcus,
            symbol: "ZEC".into(),
            side: Side::Sell,
        };
        // 1. Old order enters PendingCancel
        oms.set(
            k.clone(),
            SlotState::PendingCancel {
                order_id: "old-ord".into(),
                cloid: "c-old".into(),
                ts_us: now_us(),
            },
        );
        // 2. Private WS delivers CANCELED early -> slot becomes Flat
        oms.on_order_update(
            VenueId::Arcus,
            "ZEC",
            Side::Sell,
            "old-ord",
            "c-old",
            OrderStatus::Canceled,
            0.038,
            0.0,
        );
        assert!(matches!(oms.get(&k), SlotState::Flat));
        // 3. Engine places a brand-new order -> slot is now Resting(new-ord)
        oms.set(
            k.clone(),
            SlotState::Resting {
                order_id: "new-ord".into(),
                cloid: "c-new".into(),
                px: 733.0,
                qty: 0.038,
                remaining: 0.038,
                placed_ts_us: now_us(),
                last_modify_us: now_us(),
            },
        );
        // 4. Slow HTTP cancel_order("old-ord") returns -> MUST NOT wipe Resting(new-ord)!
        assert!(!oms.finish_cancel(&k, "old-ord", SlotState::Flat));
        match oms.get(&k) {
            SlotState::Resting { order_id, .. } => assert_eq!(order_id, "new-ord"),
            other => panic!("expected Resting(new-ord), got {:?}", other),
        }
    }
}
