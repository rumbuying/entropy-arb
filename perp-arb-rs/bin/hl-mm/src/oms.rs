use arb_core::{AccountSnapshot, FillEvent, OrderUpdateEvent, Side, VenueId};
use arb_venues::hyperliquid::HlOpenOrder;
use arb_venues::traits::FillDeduper;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveSlotStatus {
    Open,
    Canceling,
}

#[derive(Debug, Clone)]
pub struct LiveRestingOrder {
    pub order_id: String,
    pub cloid: String,
    #[allow(dead_code)]
    pub side: Side,
    pub price: f64,
    pub orig_qty: f64,
    pub rem_qty: f64,
    pub filled_qty: f64,
    pub reduce_only: bool,
    pub status: LiveSlotStatus,
    pub cancel_sent_ms: i64,
}

impl LiveRestingOrder {
    pub fn new_open(
        order_id: String,
        cloid: String,
        side: Side,
        price: f64,
        qty: f64,
        reduce_only: bool,
    ) -> Self {
        Self {
            order_id,
            cloid,
            side,
            price,
            orig_qty: qty,
            rem_qty: qty,
            filled_qty: 0.0,
            reduce_only,
            status: LiveSlotStatus::Open,
            cancel_sent_ms: 0,
        }
    }

    pub fn matches_id(&self, order_id: &str, cloid: &str) -> bool {
        (!order_id.is_empty() && !self.order_id.is_empty() && self.order_id == order_id)
            || (!cloid.is_empty() && !self.cloid.is_empty() && self.cloid == cloid)
    }
}

#[derive(Debug, Default, Clone)]
pub struct LiveOrders {
    pub bid: Option<LiveRestingOrder>,
    pub ask: Option<LiveRestingOrder>,
    /// Optional outer passive grid rungs beyond L0 (`bid`/`ask`) for multi-level `io-grid` Live OMS.
    pub extra_bids: Vec<LiveRestingOrder>,
    pub extra_asks: Vec<LiveRestingOrder>,
    pub last_action_ms: i64,
    pub needs_reconcile: bool,
}

impl LiveOrders {
    pub fn has_any(&self) -> bool {
        self.bid.is_some()
            || self.ask.is_some()
            || !self.extra_bids.is_empty()
            || !self.extra_asks.is_empty()
    }

    pub fn has_any_side(&self, side: Side) -> bool {
        match side {
            Side::Buy => self.bid.is_some() || !self.extra_bids.is_empty(),
            Side::Sell => self.ask.is_some() || !self.extra_asks.is_empty(),
        }
    }

    pub fn has_pending_cancel(&self) -> bool {
        self.bid
            .as_ref()
            .map(|o| o.status == LiveSlotStatus::Canceling)
            .unwrap_or(false)
            || self
                .ask
                .as_ref()
                .map(|o| o.status == LiveSlotStatus::Canceling)
                .unwrap_or(false)
            || self
                .extra_bids
                .iter()
                .any(|o| o.status == LiveSlotStatus::Canceling)
            || self
                .extra_asks
                .iter()
                .any(|o| o.status == LiveSlotStatus::Canceling)
    }

    #[allow(dead_code)]
    pub fn slot(&self, side: Side) -> Option<&LiveRestingOrder> {
        match side {
            Side::Buy => self.bid.as_ref(),
            Side::Sell => self.ask.as_ref(),
        }
    }

    pub fn slot_mut(&mut self, side: Side) -> &mut Option<LiveRestingOrder> {
        match side {
            Side::Buy => &mut self.bid,
            Side::Sell => &mut self.ask,
        }
    }

    pub fn extras(&self, side: Side) -> &[LiveRestingOrder] {
        match side {
            Side::Buy => &self.extra_bids,
            Side::Sell => &self.extra_asks,
        }
    }

    pub fn extras_mut(&mut self, side: Side) -> &mut Vec<LiveRestingOrder> {
        match side {
            Side::Buy => &mut self.extra_bids,
            Side::Sell => &mut self.extra_asks,
        }
    }

    /// Mark an open order as `Canceling` WITHOUT deleting the local record before exchange confirmation.
    /// Returns `Some((order_id, cloid))` if a cancel request should be dispatched.
    #[allow(dead_code)]
    pub fn begin_cancel(
        &mut self,
        side: Side,
        now_ms: i64,
        retry_after_ms: i64,
    ) -> Option<(String, String)> {
        let ord = self.slot_mut(side).as_mut()?;
        if ord.status == LiveSlotStatus::Canceling && now_ms - ord.cancel_sent_ms < retry_after_ms {
            return None;
        }
        ord.status = LiveSlotStatus::Canceling;
        ord.cancel_sent_ms = now_ms;
        Some((ord.order_id.clone(), ord.cloid.clone()))
    }

    /// Mark L0 and/or all outer grid orders on `side` as `Canceling`, returning `(order_id, cloid)` items to cancel.
    pub fn begin_cancel_all_side(
        &mut self,
        side: Side,
        include_l0: bool,
        include_extras: bool,
        now_ms: i64,
        retry_after_ms: i64,
    ) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if include_l0 {
            if let Some(ord) = self.slot_mut(side).as_mut() {
                if ord.status != LiveSlotStatus::Canceling
                    || now_ms - ord.cancel_sent_ms >= retry_after_ms
                {
                    ord.status = LiveSlotStatus::Canceling;
                    ord.cancel_sent_ms = now_ms;
                    out.push((ord.order_id.clone(), ord.cloid.clone()));
                }
            }
        }
        if include_extras {
            for ord in self.extras_mut(side).iter_mut() {
                if ord.status != LiveSlotStatus::Canceling
                    || now_ms - ord.cancel_sent_ms >= retry_after_ms
                {
                    ord.status = LiveSlotStatus::Canceling;
                    ord.cancel_sent_ms = now_ms;
                    out.push((ord.order_id.clone(), ord.cloid.clone()));
                }
            }
        }
        out
    }

    /// Mark specific outer rung indices on `side` as `Canceling` for selective grid diff cancels.
    pub fn begin_cancel_extra_indices(
        &mut self,
        side: Side,
        indices: &[usize],
        now_ms: i64,
        retry_after_ms: i64,
    ) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let extras = self.extras_mut(side);
        for &idx in indices {
            if let Some(ord) = extras.get_mut(idx) {
                if ord.status != LiveSlotStatus::Canceling
                    || now_ms - ord.cancel_sent_ms >= retry_after_ms
                {
                    ord.status = LiveSlotStatus::Canceling;
                    ord.cancel_sent_ms = now_ms;
                    out.push((ord.order_id.clone(), ord.cloid.clone()));
                }
            }
        }
        out
    }

    /// Process exchange cancel outcome across L0 or outer grid rungs:
    /// - `Ok(())`: exchange confirmed canceled (or already absent) -> remove slot cleanly.
    /// - `Err(_)`: keep slot in `Canceling` and set `needs_reconcile = true` so watchdog verifies truth!
    pub fn on_cancel_ack(
        &mut self,
        side: Side,
        order_id: &str,
        cloid: &str,
        result: Result<(), &str>,
    ) {
        let matches_l0 = self
            .slot(side)
            .map(|o| o.matches_id(order_id, cloid))
            .unwrap_or(false);
        if matches_l0 {
            let slot = self.slot_mut(side);
            match result {
                Ok(()) => {
                    *slot = None;
                }
                Err(_) => {
                    if let Some(o) = slot.as_mut() {
                        o.status = LiveSlotStatus::Canceling;
                    }
                    self.needs_reconcile = true;
                }
            }
            return;
        }
        let pos_opt = self
            .extras(side)
            .iter()
            .position(|o| o.matches_id(order_id, cloid));
        if let Some(idx) = pos_opt {
            match result {
                Ok(()) => {
                    self.extras_mut(side).remove(idx);
                }
                Err(_) => {
                    if let Some(o) = self.extras_mut(side).get_mut(idx) {
                        o.status = LiveSlotStatus::Canceling;
                    }
                    self.needs_reconcile = true;
                }
            }
        }
    }

    /// Apply a fill by `order_id / cloid` with exact partial-fill `rem_qty` tracking across L0 & outer rungs!
    /// Never wipes a partially filled resting order! Handles late fills arriving while `Canceling`.
    /// Returns `true` if the order matched locally (`false` triggers an async reconcile flag).
    pub fn apply_fill_event(&mut self, fill: &FillEvent, min_base: f64) -> bool {
        let fill_qty = fill.qty_delta.abs();
        let eps = (min_base * 0.5).max(1e-10);
        if let Some(ord) = self.slot_mut(fill.side).as_mut() {
            if ord.matches_id(&fill.order_id, &fill.client_order_id) {
                ord.filled_qty += fill_qty;
                ord.rem_qty = (ord.rem_qty - fill_qty).max(0.0);
                if ord.order_id.is_empty() && !fill.order_id.is_empty() {
                    ord.order_id = fill.order_id.clone();
                }
                if ord.rem_qty <= eps {
                    *self.slot_mut(fill.side) = None;
                }
                return true;
            }
        }
        if let Some(idx) = self
            .extras(fill.side)
            .iter()
            .position(|o| o.matches_id(&fill.order_id, &fill.client_order_id))
        {
            let extras = self.extras_mut(fill.side);
            let ord = &mut extras[idx];
            ord.filled_qty += fill_qty;
            ord.rem_qty = (ord.rem_qty - fill_qty).max(0.0);
            if ord.order_id.is_empty() && !fill.order_id.is_empty() {
                ord.order_id = fill.order_id.clone();
            }
            if ord.rem_qty <= eps {
                extras.remove(idx);
            }
            return true;
        }
        if self.has_any_side(fill.side) {
            // Different order id on same side (late fill from previous order / orphan): flag reconcile
            self.needs_reconcile = true;
        }
        false
    }

    /// Apply an order status update by `order_id / cloid` with remaining qty sync across L0 & outer rungs.
    pub fn apply_order_update(&mut self, ou: &OrderUpdateEvent, min_base: f64) {
        let eps = (min_base * 0.5).max(1e-10);
        if let Some(ord) = self.slot_mut(ou.side).as_mut() {
            if ord.matches_id(&ou.order_id, &ou.client_order_id) {
                if ord.order_id.is_empty() && !ou.order_id.is_empty() {
                    ord.order_id = ou.order_id.clone();
                }
                if ou.status.is_terminal() {
                    *self.slot_mut(ou.side) = None;
                    return;
                }
                if ou.orig_qty > 0.0 {
                    ord.orig_qty = ou.orig_qty;
                    ord.filled_qty = ou.filled_qty.max(ord.filled_qty);
                    ord.rem_qty = (ord.orig_qty - ord.filled_qty).max(0.0);
                    if ord.rem_qty <= eps {
                        *self.slot_mut(ou.side) = None;
                    }
                }
                return;
            }
        }
        if let Some(idx) = self
            .extras(ou.side)
            .iter()
            .position(|o| o.matches_id(&ou.order_id, &ou.client_order_id))
        {
            let extras = self.extras_mut(ou.side);
            if ou.status.is_terminal() {
                extras.remove(idx);
                return;
            }
            let ord = &mut extras[idx];
            if ord.order_id.is_empty() && !ou.order_id.is_empty() {
                ord.order_id = ou.order_id.clone();
            }
            if ou.orig_qty > 0.0 {
                ord.orig_qty = ou.orig_qty;
                ord.filled_qty = ou.filled_qty.max(ord.filled_qty);
                ord.rem_qty = (ord.orig_qty - ord.filled_qty).max(0.0);
                if ord.rem_qty <= eps {
                    extras.remove(idx);
                }
            }
        }
    }
}

/// Venue-level liveness & safety state gating LIVE quoting across market + private streams.
#[derive(Debug, Clone)]
pub struct VenueHealth {
    pub market_up: bool,
    pub private_up: bool,
    pub reconciled: bool,
    pub pending_cancel_all: bool,
    pub freeze_reason: Option<String>,
    /// Local timestamp (ms) of the last watchdog reconcile attempt (prevents 250ms HTTP storms).
    pub last_reconcile_attempt_ms: i64,
    /// Local timestamp (ms) of the last watchdog emergency cancel-all attempt.
    pub last_cancel_all_attempt_ms: i64,
    /// Local clock (us) right BEFORE the last authoritative position snapshot request was sent.
    /// Any WS fill with `recv_ts_us <= last_pos_reconcile_start_us` was already buffered before
    /// the position snapshot and must not be double-applied to `ledger.qty`.
    pub last_pos_reconcile_start_us: i64,
}

impl Default for VenueHealth {
    fn default() -> Self {
        Self {
            market_up: false,
            private_up: false,
            reconciled: false,
            pending_cancel_all: false,
            freeze_reason: Some("boot_reconciling".into()),
            last_reconcile_attempt_ms: 0,
            last_cancel_all_attempt_ms: 0,
            last_pos_reconcile_start_us: 0,
        }
    }
}

impl VenueHealth {
    #[allow(dead_code)]
    pub fn can_quote(&self, needs_private: bool) -> bool {
        self.market_up
            && (!needs_private || self.private_up)
            && self.reconciled
            && !self.pending_cancel_all
            && self.freeze_reason.is_none()
    }
}

/// Full live OMS safety supervisor:
/// - Idempotent fill deduplicator (`trade_id`)
/// - Per-venue stream liveness + freeze-on-disconnect + forced cancel-all
/// - Startup & reconnect position/order reconciliation
pub struct LiveOmsGuard {
    pub deduper: FillDeduper,
    pub venues: HashMap<VenueId, VenueHealth>,
    /// Per-(venue, symbol) max simultaneous open orders allowed per side (`1` for single-level tracks;
    /// `grid_levels` for multi-level `io-grid` tracks so restart reconcile restores all rungs cleanly).
    pub max_levels_per_side: HashMap<(VenueId, String), usize>,
}

impl Default for LiveOmsGuard {
    fn default() -> Self {
        Self {
            deduper: FillDeduper::new(4096),
            venues: HashMap::new(),
            max_levels_per_side: HashMap::new(),
        }
    }
}

#[derive(Debug, Default)]
pub struct ReconcileReport {
    pub positions_restored: usize,
    pub orders_restored: usize,
    pub orphan_orders_to_cancel: Vec<(String, String, String)>, // (symbol, oid, cloid)
}

impl LiveOmsGuard {
    pub fn register_venue(&mut self, venue: VenueId, initial_reconciled: bool) {
        self.venues.insert(
            venue,
            VenueHealth {
                market_up: true,
                private_up: true,
                reconciled: initial_reconciled,
                pending_cancel_all: false,
                freeze_reason: if initial_reconciled {
                    None
                } else {
                    Some("boot_reconciling".into())
                },
                last_reconcile_attempt_ms: 0,
                last_cancel_all_attempt_ms: 0,
                last_pos_reconcile_start_us: 0,
            },
        );
    }

    pub fn can_attempt_reconcile(&self, venue: VenueId, now_ms: i64, cooldown_ms: i64) -> bool {
        self.venues
            .get(&venue)
            .map(|vh| {
                vh.last_reconcile_attempt_ms == 0
                    || now_ms - vh.last_reconcile_attempt_ms >= cooldown_ms
            })
            .unwrap_or(true)
    }

    pub fn mark_reconcile_attempt(&mut self, venue: VenueId, now_ms: i64) {
        self.venues.entry(venue).or_default().last_reconcile_attempt_ms = now_ms;
    }

    pub fn can_attempt_cancel_all(&self, venue: VenueId, now_ms: i64, cooldown_ms: i64) -> bool {
        self.venues
            .get(&venue)
            .map(|vh| {
                vh.last_cancel_all_attempt_ms == 0
                    || now_ms - vh.last_cancel_all_attempt_ms >= cooldown_ms
            })
            .unwrap_or(true)
    }

    pub fn mark_cancel_all_attempt(&mut self, venue: VenueId, now_ms: i64) {
        self.venues.entry(venue).or_default().last_cancel_all_attempt_ms = now_ms;
    }

    pub fn record_pos_reconcile_start(&mut self, venue: VenueId, snap_start_us: i64) {
        let vh = self.venues.entry(venue).or_default();
        if snap_start_us > vh.last_pos_reconcile_start_us {
            vh.last_pos_reconcile_start_us = snap_start_us;
        }
    }

    /// Returns `false` if this WS fill was already received locally BEFORE the last authoritative
    /// position snapshot request was sent (meaning `restore_exchange_position` already applied it).
    pub fn should_apply_fill_to_ledger(&self, venue: VenueId, recv_ts_us: i64) -> bool {
        let Some(vh) = self.venues.get(&venue) else {
            return true;
        };
        if recv_ts_us > 0 && vh.last_pos_reconcile_start_us > 0 {
            recv_ts_us > vh.last_pos_reconcile_start_us
        } else {
            true
        }
    }

    pub fn on_market_stream_down(&mut self, venue: VenueId) {
        let vh = self.venues.entry(venue).or_default();
        vh.market_up = false;
        vh.reconciled = false;
        vh.pending_cancel_all = true;
        vh.freeze_reason = Some(format!("market_stream_down:{}", venue));
    }

    pub fn on_private_stream_down(&mut self, venue: VenueId) {
        let vh = self.venues.entry(venue).or_default();
        vh.private_up = false;
        vh.reconciled = false;
        vh.pending_cancel_all = true;
        vh.freeze_reason = Some(format!("private_stream_down:{}", venue));
    }

    pub fn on_market_stream_up(&mut self, venue: VenueId) {
        let vh = self.venues.entry(venue).or_default();
        vh.market_up = true;
    }

    pub fn on_private_stream_ready(&mut self, venue: VenueId) {
        let vh = self.venues.entry(venue).or_default();
        vh.private_up = true;
    }

    pub fn is_pair_allowed(&self, maker: VenueId, leader: Option<VenueId>) -> Result<(), &'static str> {
        let Some(mv) = self.venues.get(&maker) else {
            return Err("venue_unregistered");
        };
        if !mv.market_up {
            return Err("maker_stream_down");
        }
        if !mv.private_up {
            return Err("private_stream_down");
        }
        if mv.pending_cancel_all {
            return Err("pending_cancel_all");
        }
        if !mv.reconciled || mv.freeze_reason.is_some() {
            return Err("reconciling");
        }
        if let Some(lv) = leader {
            if let Some(lh) = self.venues.get(&lv) {
                if !lh.market_up {
                    return Err("leader_stream_down");
                }
            }
        }
        Ok(())
    }

    pub fn set_symbol_max_levels(&mut self, venue: VenueId, symbol: &str, max_levels: usize) {
        self.max_levels_per_side
            .insert((venue, symbol.to_uppercase()), max_levels.max(1));
    }

    pub fn symbol_max_levels(&self, venue: VenueId, symbol: &str) -> usize {
        self.max_levels_per_side
            .get(&(venue, symbol.to_uppercase()))
            .copied()
            .unwrap_or(1)
    }

    /// Lightweight order-only reconcile: rebuilds `live_orders` from authoritative `frontendOpenOrders`
    /// WITHOUT touching `ledger.qty` (eliminating WS fill vs REST position double-count races on
    /// routine ALO `WouldCross` / cancel-retry order checks!).
    /// Supports both single-slot tracks (`max_levels = 1`) and multi-level `io-grid` (`max_levels > 1`).
    pub fn apply_open_orders_reconcile(
        &mut self,
        venue: VenueId,
        managed_symbols: &HashSet<String>,
        open_orders: &[HlOpenOrder],
        live_orders: &mut HashMap<String, LiveOrders>,
    ) -> ReconcileReport {
        let mut rep = ReconcileReport::default();
        for sym in managed_symbols {
            let k = format!("{}:{}", venue, sym);
            let lo = live_orders.entry(k).or_default();
            lo.bid = None;
            lo.ask = None;
            lo.extra_bids.clear();
            lo.extra_asks.clear();
            lo.needs_reconcile = false;
        }
        // Group managed open orders by (symbol, side) and sort best-to-worst (reduce_only first!)
        let mut grouped: HashMap<(String, Side), Vec<&HlOpenOrder>> = HashMap::new();
        for oo in open_orders {
            let su = oo.symbol.to_uppercase();
            if !managed_symbols.contains(&su) {
                continue;
            }
            grouped.entry((su, oo.side)).or_default().push(oo);
        }
        for ((su, side), mut list) in grouped {
            list.sort_by(|a, b| {
                // Prioritize reduce_only into L0, then best price (highest Bid / lowest Ask)
                b.reduce_only.cmp(&a.reduce_only).then_with(|| match side {
                    Side::Buy => b
                        .price
                        .partial_cmp(&a.price)
                        .unwrap_or(std::cmp::Ordering::Equal),
                    Side::Sell => a
                        .price
                        .partial_cmp(&b.price)
                        .unwrap_or(std::cmp::Ordering::Equal),
                })
            });
            let max_lvls = self.symbol_max_levels(venue, &su);
            let k = format!("{}:{}", venue, su);
            let lo = live_orders.entry(k).or_default();
            for (idx, oo) in list.into_iter().enumerate() {
                if idx >= max_lvls {
                    rep.orphan_orders_to_cancel.push((
                        su.clone(),
                        oo.order_id.clone(),
                        oo.cloid.clone(),
                    ));
                    continue;
                }
                let mut rec = LiveRestingOrder::new_open(
                    oo.order_id.clone(),
                    oo.cloid.clone(),
                    oo.side,
                    oo.price,
                    oo.orig_qty.max(oo.qty),
                    oo.reduce_only,
                );
                rec.rem_qty = oo.qty;
                rec.filled_qty = (rec.orig_qty - rec.rem_qty).max(0.0);
                if idx == 0 {
                    *lo.slot_mut(side) = Some(rec);
                } else {
                    lo.extras_mut(side).push(rec);
                }
                rep.orders_restored += 1;
            }
        }
        rep
    }

    /// Reconcile local `live_orders` and open positions against authoritative exchange snapshots.
    /// - Restores exact open orders for configured symbols on `venue`.
    /// - Flags any duplicate-side or unmanaged open orders for immediate cancellation.
    /// - Marks venue reconciled ONLY once `orphan_orders_to_cancel` is empty (or after caller cancels them).
    pub fn apply_exchange_reconcile(
        &mut self,
        venue: VenueId,
        managed_symbols: &HashSet<String>,
        snap: &AccountSnapshot,
        open_orders: &[HlOpenOrder],
        live_orders: &mut HashMap<String, LiveOrders>,
        mut apply_position: impl FnMut(&str, f64, f64),
    ) -> ReconcileReport {
        let mut rep = self.apply_open_orders_reconcile(
            venue,
            managed_symbols,
            open_orders,
            live_orders,
        );

        // Sync authoritative positions for all managed symbols on this venue (0 if absent from snap)
        let mut pos_map: HashMap<String, (f64, f64)> = HashMap::new();
        for p in &snap.positions {
            let su = p.symbol.to_uppercase();
            if managed_symbols.contains(&su) && p.size.abs() > 1e-12 {
                pos_map.insert(su, (p.size, p.entry_px.unwrap_or(0.0)));
            }
        }
        for sym in managed_symbols {
            if let Some(&(sz, epx)) = pos_map.get(sym) {
                apply_position(sym, sz, epx);
                rep.positions_restored += 1;
            } else {
                apply_position(sym, 0.0, 0.0);
            }
        }

        if let Some(vh) = self.venues.get_mut(&venue) {
            if rep.orphan_orders_to_cancel.is_empty() && !vh.pending_cancel_all {
                vh.reconciled = true;
                vh.freeze_reason = None;
            }
        }
        rep
    }

    pub fn mark_cancel_all_verified(&mut self, venue: VenueId) {
        if let Some(vh) = self.venues.get_mut(&venue) {
            vh.pending_cancel_all = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arb_core::VenuePosition;

    fn mk_fill(oid: &str, cloid: &str, tid: &str, side: Side, qty: f64) -> FillEvent {
        FillEvent {
            venue: VenueId::EntropyIo,
            symbol: "NVDA".into(),
            order_id: oid.into(),
            client_order_id: cloid.into(),
            trade_id: tid.into(),
            side,
            qty_delta: qty,
            price: 100.0,
            fee_usd: 0.003,
            is_maker: true,
            exchange_ts_us: 1_000_000,
            recv_ts_us: 1_000_100,
        }
    }

    #[test]
    fn test_partial_fill_retains_resting_order_until_fully_filled_and_dedupes() {
        let mut guard = LiveOmsGuard::default();
        let mut lo = LiveOrders::default();
        lo.bid = Some(LiveRestingOrder::new_open(
            "101".into(),
            "0xabc".into(),
            Side::Buy,
            100.0,
            1.5,
            false,
        ));

        // 1. Partial fill of 0.6 -> order MUST remain open with rem_qty = 0.9!
        let f1 = mk_fill("101", "0xabc", "t1", Side::Buy, 0.6);
        assert!(guard.deduper.insert_if_new(f1.trade_id.clone()));
        assert!(lo.apply_fill_event(&f1, 0.01));
        let rem = lo.bid.as_ref().expect("partial fill must NOT drop resting order!");
        assert!((rem.rem_qty - 0.9).abs() < 1e-9);
        assert!((rem.filled_qty - 0.6).abs() < 1e-9);

        // 2. Duplicate fill t1 -> MUST be rejected by deduper!
        assert!(!guard.deduper.insert_if_new(f1.trade_id.clone()));

        // 3. Final fill of 0.9 -> order clears cleanly!
        let f2 = mk_fill("101", "0xabc", "t2", Side::Buy, 0.9);
        assert!(guard.deduper.insert_if_new(f2.trade_id.clone()));
        assert!(lo.apply_fill_event(&f2, 0.01));
        assert!(lo.bid.is_none());
    }

    #[test]
    fn test_cancel_failure_retains_slot_and_late_fill_during_canceling_clears() {
        let mut lo = LiveOrders::default();
        lo.ask = Some(LiveRestingOrder::new_open(
            "202".into(),
            "0xdef".into(),
            Side::Sell,
            101.0,
            2.0,
            false,
        ));

        // 1. Begin cancel -> slot stays present in Canceling state
        let (oid, cloid) = lo.begin_cancel(Side::Sell, 5000, 1000).unwrap();
        assert_eq!(oid, "202");
        assert_eq!(cloid, "0xdef");
        assert_eq!(lo.ask.as_ref().unwrap().status, LiveSlotStatus::Canceling);

        // 2. Cancel HTTP call FAILS -> slot MUST NOT be deleted; needs_reconcile flagged!
        lo.on_cancel_ack(Side::Sell, "202", "0xdef", Err("timeout"));
        assert!(lo.ask.is_some());
        assert!(lo.needs_reconcile);

        // 3. Late partial fill (0.5) arrives while Canceling -> rem_qty drops to 1.5
        let late1 = mk_fill("202", "0xdef", "t_late1", Side::Sell, 0.5);
        assert!(lo.apply_fill_event(&late1, 0.01));
        assert!((lo.ask.as_ref().unwrap().rem_qty - 1.5).abs() < 1e-9);

        // 4. Retry cancel succeeds -> slot cleared cleanly!
        let (oid2, cloid2) = lo.begin_cancel(Side::Sell, 6500, 1000).unwrap();
        assert_eq!(oid2, "202");
        assert_eq!(cloid2, "0xdef");
        lo.on_cancel_ack(Side::Sell, "202", "0xdef", Ok(()));
        assert!(lo.ask.is_none());
    }

    #[test]
    fn test_cancel_ack_works_for_restored_order_with_empty_cloid_and_fill_reconcile_fence() {
        let mut lo = LiveOrders::default();
        lo.bid = Some(LiveRestingOrder::new_open(
            "77701".into(),
            String::new(),
            Side::Buy,
            100.0,
            1.0,
            false,
        ));
        let (oid, cloid) = lo.begin_cancel(Side::Buy, 1_000, 1_000).unwrap();
        assert_eq!(oid, "77701");
        assert!(cloid.is_empty());
        lo.on_cancel_ack(Side::Buy, &oid, &cloid, Ok(()));
        assert!(lo.bid.is_none());

        let mut guard = LiveOmsGuard::default();
        guard.register_venue(VenueId::EntropyIo, true);
        guard.record_pos_reconcile_start(VenueId::EntropyIo, 5_000_000);
        // Buffered WS fill received before snapshot request MUST NOT be double-applied
        assert!(!guard.should_apply_fill_to_ledger(VenueId::EntropyIo, 4_999_500));
        assert!(!guard.should_apply_fill_to_ledger(VenueId::EntropyIo, 5_000_000));
        // Fresh WS fill received after snapshot request MUST be applied
        assert!(guard.should_apply_fill_to_ledger(VenueId::EntropyIo, 5_000_001));

        // Cooldown prevents 250ms reconcile/cancel storms
        assert!(guard.can_attempt_reconcile(VenueId::EntropyIo, 10_000, 2_000));
        guard.mark_reconcile_attempt(VenueId::EntropyIo, 10_000);
        assert!(!guard.can_attempt_reconcile(VenueId::EntropyIo, 10_250, 2_000));
        assert!(guard.can_attempt_reconcile(VenueId::EntropyIo, 12_000, 2_000));
    }

    #[test]
    fn test_disconnect_freezes_quoting_and_reconcile_restores_positions_and_orders() {
        let mut guard = LiveOmsGuard::default();
        guard.register_venue(VenueId::EntropyIo, true);
        guard.register_venue(VenueId::HlXyz, true);
        assert!(guard.is_pair_allowed(VenueId::EntropyIo, Some(VenueId::HlXyz)).is_ok());

        // Leader stream disconnect -> IMMEDIATELY blocks quoting on dependent maker pair!
        guard.on_market_stream_down(VenueId::HlXyz);
        assert_eq!(
            guard.is_pair_allowed(VenueId::EntropyIo, Some(VenueId::HlXyz)),
            Err("leader_stream_down")
        );

        // Private stream disconnect -> blocks quoting & demands cancel_all + reconcile!
        guard.on_private_stream_down(VenueId::EntropyIo);
        assert_eq!(
            guard.is_pair_allowed(VenueId::EntropyIo, Some(VenueId::HlXyz)),
            Err("private_stream_down")
        );
        assert!(guard.venues[&VenueId::EntropyIo].pending_cancel_all);

        // Streams come back up, cancel_all verified, and exchange reconcile runs:
        guard.on_market_stream_up(VenueId::HlXyz);
        guard.on_private_stream_ready(VenueId::EntropyIo);
        guard.mark_cancel_all_verified(VenueId::EntropyIo);
        // Still blocked until reconcile confirms exchange state!
        assert_eq!(
            guard.is_pair_allowed(VenueId::EntropyIo, Some(VenueId::HlXyz)),
            Err("reconciling")
        );

        let managed: HashSet<String> = ["NVDA".to_string(), "DRAM".to_string()].into_iter().collect();
        let snap = AccountSnapshot {
            venue: Some(VenueId::EntropyIo),
            equity_usd: 3512.50,
            free_collateral_usd: 3200.0,
            margin_used_usd: 312.5,
            positions: vec![VenuePosition {
                symbol: "NVDA".into(),
                size: 1.25,
                entry_px: Some(135.50),
                unrealized_pnl: Some(1.2),
                liq_px: None,
            }],
            ts_us: 1000,
        };
        let open_orders = vec![
            HlOpenOrder {
                symbol: "NVDA".into(),
                order_id: "5001".into(),
                cloid: "0x1111".into(),
                side: Side::Sell,
                price: 136.0,
                qty: 1.0,
                orig_qty: 1.25,
                reduce_only: true,
            },
            // Unmanaged symbol (e.g. owned by perp-arb-rs) MUST NOT be touched!
            HlOpenOrder {
                symbol: "BTC".into(),
                order_id: "9999".into(),
                cloid: "0x9999".into(),
                side: Side::Buy,
                price: 90000.0,
                qty: 0.1,
                orig_qty: 0.1,
                reduce_only: false,
            },
        ];
        let mut live_orders = HashMap::new();
        let mut restored_pos = HashMap::new();
        let rep = guard.apply_exchange_reconcile(
            VenueId::EntropyIo,
            &managed,
            &snap,
            &open_orders,
            &mut live_orders,
            |sym, sz, px| {
                restored_pos.insert(sym.to_string(), (sz, px));
            },
        );
        assert_eq!(rep.positions_restored, 1);
        assert_eq!(rep.orders_restored, 1);
        assert!(rep.orphan_orders_to_cancel.is_empty());
        assert_eq!(restored_pos["NVDA"], (1.25, 135.50));
        assert_eq!(restored_pos["DRAM"], (0.0, 0.0));
        let nvda_ask = live_orders["entropy-io:NVDA"].ask.as_ref().unwrap();
        assert_eq!(nvda_ask.order_id, "5001");
        assert!((nvda_ask.rem_qty - 1.0).abs() < 1e-9);
        assert!((nvda_ask.filled_qty - 0.25).abs() < 1e-9);
        assert!(guard.is_pair_allowed(VenueId::EntropyIo, Some(VenueId::HlXyz)).is_ok());
    }

    #[test]
    fn test_multi_level_io_grid_reconcile_fills_and_cancel_acks() {
        let mut guard = LiveOmsGuard::default();
        guard.register_venue(VenueId::EntropyIo, true);
        guard.set_symbol_max_levels(VenueId::EntropyIo, "PRL", 3);
        let managed: HashSet<String> = ["PRL".to_string()].into_iter().collect();

        // 4 resting bids on exchange (unsorted) when max_levels=3 -> best 3 restored, worst 1 flagged orphan!
        let open_orders = vec![
            HlOpenOrder { symbol: "PRL".into(), order_id: "b4".into(), cloid: "0xb4".into(), side: Side::Buy, price: 94.0, qty: 0.5, orig_qty: 0.5, reduce_only: false },
            HlOpenOrder { symbol: "PRL".into(), order_id: "b2".into(), cloid: "0xb2".into(), side: Side::Buy, price: 98.0, qty: 0.5, orig_qty: 0.5, reduce_only: false },
            HlOpenOrder { symbol: "PRL".into(), order_id: "b1".into(), cloid: "0xb1".into(), side: Side::Buy, price: 99.0, qty: 0.5, orig_qty: 0.5, reduce_only: false },
            HlOpenOrder { symbol: "PRL".into(), order_id: "b3".into(), cloid: "0xb3".into(), side: Side::Buy, price: 96.0, qty: 0.5, orig_qty: 0.5, reduce_only: false },
        ];
        let mut live_orders = HashMap::new();
        let rep = guard.apply_open_orders_reconcile(
            VenueId::EntropyIo,
            &managed,
            &open_orders,
            &mut live_orders,
        );
        assert_eq!(rep.orders_restored, 3);
        assert_eq!(rep.orphan_orders_to_cancel.len(), 1);
        assert_eq!(rep.orphan_orders_to_cancel[0].1, "b4");

        let lo = live_orders.get_mut("entropy-io:PRL").unwrap();
        assert_eq!(lo.bid.as_ref().unwrap().order_id, "b1");
        assert_eq!(lo.extra_bids.len(), 2);
        assert_eq!(lo.extra_bids[0].order_id, "b2");
        assert_eq!(lo.extra_bids[1].order_id, "b3");

        // Partial & full fill on outer rung b3 must leave L0 (b1) and b2 intact!
        let f_part = mk_fill("b3", "0xb3", "tf1", Side::Buy, 0.2);
        assert!(lo.apply_fill_event(&f_part, 0.01));
        assert!((lo.extra_bids[1].rem_qty - 0.3).abs() < 1e-9);
        assert_eq!(lo.bid.as_ref().unwrap().order_id, "b1");

        let f_done = mk_fill("b3", "0xb3", "tf2", Side::Buy, 0.3);
        assert!(lo.apply_fill_event(&f_done, 0.01));
        assert_eq!(lo.extra_bids.len(), 1);
        assert_eq!(lo.extra_bids[0].order_id, "b2");

        // Begin cancel all on Buy cancels BOTH L0 (b1) and outer rung (b2)
        let items = lo.begin_cancel_all_side(Side::Buy, true, true, 1000, 1200);
        assert_eq!(items.len(), 2);
        assert!(lo.has_pending_cancel());

        // Failed ack on b2 keeps it in Canceling + sets needs_reconcile
        lo.on_cancel_ack(Side::Buy, "b2", "0xb2", Err("timeout"));
        assert!(lo.needs_reconcile);
        assert_eq!(lo.extra_bids.len(), 1);
        // Success ack on b1 clears L0, retry success on b2 clears outer rung
        lo.on_cancel_ack(Side::Buy, "b1", "0xb1", Ok(()));
        assert!(lo.bid.is_none());
        lo.on_cancel_ack(Side::Buy, "b2", "0xb2", Ok(()));
        assert!(lo.extra_bids.is_empty());
        assert!(!lo.has_any_side(Side::Buy));
    }
}
