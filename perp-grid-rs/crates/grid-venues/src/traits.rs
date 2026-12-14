use anyhow::Result;
use async_trait::async_trait;
use grid_core::{
    AccountSnapshot, Candle, ExchangeOrder, FillEvent, FundingEvent, InstrumentSpec, MarketBbo,
    MarketSnapshotMeta, OrderPolicy, Side, VenueId,
};
use parking_lot::{Mutex, RwLock};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};

pub type SharedSpecs = Arc<RwLock<HashMap<(VenueId, String), InstrumentSpec>>>;
pub type SharedBbos = Arc<RwLock<HashMap<(VenueId, String), MarketBbo>>>;

#[derive(Debug, Clone)]
pub enum VenueEvent {
    BboUpdated {
        venue: VenueId,
        symbol: String,
        bbo: MarketBbo,
    },
    Fill(FillEvent),
    OrderClosed {
        venue: VenueId,
        symbol: String,
        order_id: String,
        client_order_id: Option<String>,
        status: String,
    },
    StreamUp(VenueId),
    StreamDown {
        venue: VenueId,
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub struct PlaceLimitReq {
    pub symbol: String,
    pub side: Side,
    pub price: f64,
    pub qty: f64,
    pub policy: OrderPolicy,
    pub reduce_only: bool,
    pub is_ioc: bool,
    pub client_order_id: String,
}

#[derive(Debug, Clone)]
pub struct PlaceNativeStopReq {
    pub symbol: String,
    pub side: Side,
    pub trigger_price: f64,
    pub qty: f64,
    pub client_order_id: String,
}

#[derive(Debug, Clone)]
pub struct SubmitOutcome {
    pub accepted: bool,
    pub post_only_rejected: bool,
    pub rate_limited: bool,
    pub order_id: Option<String>,
    pub client_order_id: String,
    pub filled_qty: f64,
    pub avg_px: Option<f64>,
    pub error: Option<String>,
}

impl SubmitOutcome {
    pub fn ok(order_id: String, client_order_id: String) -> Self {
        Self {
            accepted: true,
            post_only_rejected: false,
            rate_limited: false,
            order_id: Some(order_id),
            client_order_id,
            filled_qty: 0.0,
            avg_px: None,
            error: None,
        }
    }

    pub fn err(client_order_id: String, msg: impl Into<String>) -> Self {
        Self {
            accepted: false,
            post_only_rejected: false,
            rate_limited: false,
            order_id: None,
            client_order_id,
            filled_qty: 0.0,
            avg_px: None,
            error: Some(msg.into()),
        }
    }

    pub fn post_only_cross(client_order_id: String) -> Self {
        Self {
            accepted: false,
            post_only_rejected: true,
            rate_limited: false,
            order_id: None,
            client_order_id,
            filled_qty: 0.0,
            avg_px: None,
            error: Some("post_only_cross".into()),
        }
    }

    pub fn rate_limit(client_order_id: String, msg: impl Into<String>) -> Self {
        Self {
            accepted: false,
            post_only_rejected: false,
            rate_limited: true,
            order_id: None,
            client_order_id,
            filled_qty: 0.0,
            avg_px: None,
            error: Some(msg.into()),
        }
    }
}

#[async_trait]
pub trait GridVenue: Send + Sync {
    fn venue_id(&self) -> VenueId;
    fn has_credentials(&self) -> bool;
    fn is_stream_healthy(&self) -> bool;
    fn supports_native_stop(&self) -> bool {
        self.venue_id().supports_native_stop()
    }
    /// Whether the exchange supports custom client_order_id on open orders (false for Bulk).
    fn supports_client_order_id(&self) -> bool {
        true
    }

    /// Load or refresh market catalog into SharedSpecs and return available symbols.
    async fn load_markets(&self) -> Result<Vec<InstrumentSpec>>;

    /// Fetch live BBO/mark via REST (fallback when WS hasn't ticked yet).
    async fn fetch_bbo(&self, symbol: &str) -> Result<MarketBbo>;

    /// Fetch account equity, free margin, and all open positions.
    async fn fetch_account_snapshot(&self) -> Result<AccountSnapshot>;

    /// Fetch currently resting open orders (optional symbol filter).
    async fn fetch_open_orders(&self, symbol: Option<&str>) -> Result<Vec<ExchangeOrder>>;

    /// Best-effort async funding history (accounting plane ONLY; never blocks execution!).
    async fn fetch_funding_payments(&self, _symbol: Option<&str>, _since_ms: i64) -> Result<Vec<FundingEvent>> {
        Ok(Vec::new())
    }

    /// Best-effort historical OHLCV candles for ATR recommendation, trend filter & backtesting.
    async fn fetch_candles(
        &self,
        _symbol: &str,
        _interval: &str,
        _limit: usize,
    ) -> Result<Vec<Candle>> {
        Ok(Vec::new())
    }

    /// Best-effort market ticker & live funding APR snapshot for opportunity scanner & funding guards.
    async fn fetch_market_tickers(&self) -> Result<Vec<MarketSnapshotMeta>> {
        Ok(Vec::new())
    }

    /// Set leverage for a symbol (best-effort on grid creation/start).
    async fn set_leverage(&self, _symbol: &str, _leverage: u32) -> Result<()> {
        Ok(())
    }

    /// Place a limit order (PostOnly ALO, GTC, or IOC).
    async fn place_limit(&self, req: PlaceLimitReq) -> SubmitOutcome;

    /// Place a reduce-only native trigger stop-market order (Bulk / HL / Sim).
    async fn place_native_stop(&self, req: PlaceNativeStopReq) -> SubmitOutcome {
        SubmitOutcome::err(
            req.client_order_id,
            format!("{} does not support native stop orders", self.venue_id()),
        )
    }

    /// Cancel a single resting order.
    async fn cancel_order(
        &self,
        symbol: &str,
        order_id: &str,
        client_order_id: Option<&str>,
    ) -> Result<()>;

    /// Cancel all resting orders for a symbol (or entire account if None).
    async fn cancel_all(&self, symbol: Option<&str>) -> Result<()>;

    /// Spawn background WS tasks (public BBO + private fills/orders) for watched symbols.
    async fn start_streams(
        self: Arc<Self>,
        symbols: Vec<String>,
        tx: mpsc::Sender<VenueEvent>,
        shutdown: watch::Receiver<bool>,
    );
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

/// Sliding-window rate-limit pacer with adaptive HTTP 429 cooldown support.
pub struct SlidingPacer {
    max_per_window: usize,
    window: Duration,
    min_spacing: Duration,
    state: Mutex<PacerState>,
}

struct PacerState {
    timestamps: VecDeque<Instant>,
    last_grant: Option<Instant>,
    cooldown_until: Option<Instant>,
}

impl SlidingPacer {
    pub fn new(max_per_window: usize, window: Duration, min_spacing: Duration) -> Self {
        Self {
            max_per_window: max_per_window.max(1),
            window,
            min_spacing,
            state: Mutex::new(PacerState {
                timestamps: VecDeque::with_capacity(max_per_window + 4),
                last_grant: None,
                cooldown_until: None,
            }),
        }
    }

    pub fn note_cooldown(&self, dur: Duration) {
        let mut s = self.state.lock();
        let until = Instant::now() + dur;
        s.cooldown_until = Some(match s.cooldown_until {
            Some(prev) if prev > until => prev,
            _ => until,
        });
    }

    pub async fn acquire(&self) {
        loop {
            let wait = {
                let mut s = self.state.lock();
                let now = Instant::now();
                if let Some(cd) = s.cooldown_until {
                    if now < cd {
                        Some(cd - now)
                    } else {
                        s.cooldown_until = None;
                        None
                    }
                } else {
                    None
                }
                .or_else(|| {
                    while let Some(&front) = s.timestamps.front() {
                        if now.duration_since(front) >= self.window {
                            s.timestamps.pop_front();
                        } else {
                            break;
                        }
                    }
                    if let Some(last) = s.last_grant {
                        let elapsed = now.duration_since(last);
                        if elapsed < self.min_spacing {
                            return Some(self.min_spacing - elapsed);
                        }
                    }
                    if s.timestamps.len() >= self.max_per_window {
                        let oldest = *s.timestamps.front().unwrap();
                        return Some(self.window.saturating_sub(now.duration_since(oldest)) + Duration::from_millis(20));
                    }
                    s.timestamps.push_back(now);
                    s.last_grant = Some(now);
                    None
                })
            };
            match wait {
                Some(d) => tokio::time::sleep(d).await,
                None => return,
            }
        }
    }
}
