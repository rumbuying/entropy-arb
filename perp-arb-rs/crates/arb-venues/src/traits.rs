use arb_core::{
    AccountSnapshot, FillEvent, FundingUpdate, InstrumentSpec, OrderBook, OrderStatus,
    OrderUpdateEvent, Side, VenueId,
};
use async_trait::async_trait;
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

pub type SharedBooks = Arc<RwLock<HashMap<(VenueId, String), OrderBook>>>;
pub type SharedSpecs = Arc<RwLock<HashMap<(VenueId, String), InstrumentSpec>>>;

#[derive(Debug, Clone)]
pub enum MarketEvent {
    BookUpdated {
        venue: VenueId,
        symbol: String,
        recv_ts_us: i64,
    },
    Trade {
        venue: VenueId,
        symbol: String,
        /// Aggressor side (`Side::Buy` means buyer lifted ask; `Side::Sell` means seller hit bid).
        side: Side,
        price: f64,
        qty: f64,
        ts_ms: i64,
        recv_ts_us: i64,
    },
    Funding(FundingUpdate),
    StreamDown(VenueId),
    StreamUp(VenueId),
}

#[derive(Debug, Clone)]
pub enum PrivateEvent {
    Fill(FillEvent),
    OrderUpdate(OrderUpdateEvent),
    StreamReady(VenueId),
    StreamDown(VenueId),
}

#[derive(Debug, Clone)]
pub struct MakerOrderReq {
    pub symbol: String,
    pub side: Side,
    pub price: f64,
    pub qty: f64,
    pub reduce_only: bool,
    pub client_order_id: String,
}

#[derive(Debug, Clone)]
pub struct ModifyOrderReq {
    pub symbol: String,
    pub order_id: String,
    pub old_client_order_id: String,
    pub new_client_order_id: String,
    pub side: Side,
    pub new_price: f64,
    pub new_qty: f64,
    pub reduce_only: bool,
}

#[derive(Debug, Clone)]
pub struct TakerOrderReq {
    pub symbol: String,
    pub side: Side,
    pub qty: f64,
    pub limit_px: f64,
    pub reduce_only: bool,
    pub client_order_id: String,
    /// High priority (hedging naked delta) draws from reserved rate-limit slots
    pub is_hedge_priority: bool,
}

#[derive(Debug, Clone)]
pub struct SubmitOutcome {
    pub status: OrderStatus,
    pub order_id: Option<String>,
    pub client_order_id: String,
    pub filled_qty: f64,
    pub avg_px: Option<f64>,
    pub rate_limited: bool,
    pub err: Option<String>,
    pub rtt_us: i64,
}

#[derive(Debug, Clone)]
pub struct TakerOutcome {
    pub status: OrderStatus,
    pub order_id: Option<String>,
    pub filled_qty: f64,
    pub avg_px: Option<f64>,
    pub rate_limited: bool,
    pub margin_rejected: bool,
    pub unresolved: bool,
    pub err: Option<String>,
    pub send_ts_us: i64,
    pub ack_ts_us: i64,
    pub fill_ts_us: i64,
}

#[async_trait]
pub trait ExchangeAdapter: Send + Sync {
    fn venue_id(&self) -> VenueId;

    /// Leverage used to budget initial margin when the adapter enforces a lower limit.
    fn opening_leverage(&self, _symbol: &str, market_max: f64) -> f64 {
        market_max
    }
    fn supports_maker(&self) -> bool;
    fn is_ready_to_trade(&self) -> bool;
    fn rate_limit_remaining(&self) -> usize {
        1000
    }
    fn rate_limit_hedge_ok(&self) -> bool {
        true
    }
    /// Local proactive pacing check before sending a maker place (`is_modify=false`) or modify (`is_modify=true`).
    /// Prevents bursting into exchange 429 `account_empty` freezes across 20+ simultaneous symbols.
    fn try_acquire_maker_slot(&self, _is_modify: bool) -> bool {
        true
    }

    async fn place_maker_alo(&self, req: MakerOrderReq) -> SubmitOutcome;
    async fn modify_maker(&self, req: ModifyOrderReq) -> SubmitOutcome;
    async fn cancel_order(&self, symbol: &str, order_id: &str, client_order_id: &str) -> Result<(), String>;
    async fn cancel_all(&self, symbol: Option<&str>) -> Result<(), String>;
    async fn send_taker_ioc(&self, req: TakerOrderReq) -> TakerOutcome;
    /// Proactively sync venue nonce before an urgent hedge (e.g. Lighter sharing an API key with `perp-vol-rs`).
    /// Default is a zero-cost no-op for venues without sequential account nonces.
    async fn sync_nonce_before_hedge(&self) {}
    async fn fetch_account_snapshot(&self) -> anyhow::Result<AccountSnapshot>;
    /// Audit live exchange open orders against OMS-tracked IDs and cancel any orphan orders.
    async fn audit_orphan_orders(&self, _tracked_order_ids: &HashSet<String>) -> usize {
        0
    }
}

/// Bounded idempotent fill deduplicator surviving WebSocket reconnects.
#[derive(Debug)]
pub struct FillDeduper {
    cap: usize,
    set: HashSet<String>,
    order: VecDeque<String>,
}

impl FillDeduper {
    pub fn new(cap: usize) -> Self {
        Self {
            cap: cap.max(64),
            set: HashSet::with_capacity(cap.min(4096)),
            order: VecDeque::with_capacity(cap.min(4096)),
        }
    }

    /// Returns `true` if this fill key is new and inserted; `false` if duplicate.
    pub fn insert_if_new(&mut self, key: String) -> bool {
        if self.set.contains(&key) {
            return false;
        }
        if self.order.len() >= self.cap {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
        self.set.insert(key.clone());
        self.order.push_back(key);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fill_deduper() {
        let mut d = FillDeduper::new(64);
        assert!(d.insert_if_new("t1".into()));
        assert!(!d.insert_if_new("t1".into()));
        for i in 0..70 {
            d.insert_if_new(format!("k{i}"));
        }
        // oldest evicted, newest retained
        assert!(!d.insert_if_new("k69".into()));
        assert!(d.insert_if_new("t1".into()));
    }
}
