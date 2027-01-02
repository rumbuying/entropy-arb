use anyhow::Result;
use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use vol_core::{
    AccountSnapshot, ExchangeOrder, FillEvent, InstrumentSpec, MarketBbo, OrderPolicy, Side,
    VenueId,
};

pub type SharedSpecs = Arc<RwLock<HashMap<(VenueId, String), InstrumentSpec>>>;
pub type SharedBbos = Arc<RwLock<HashMap<(VenueId, String), MarketBbo>>>;

#[derive(Debug, Clone)]
pub enum VenueEvent {
    BboUpdated {
        venue: VenueId,
        /// Canonical symbol (e.g. "ETH")
        symbol: String,
        bbo: MarketBbo,
    },
    LeaderTick {
        /// Canonical symbol (e.g. "ETH")
        symbol: String,
        mid: f64,
        bid: f64,
        ask: f64,
        ts_ms: i64,
    },
    Fill(FillEvent),
    OrderClosed {
        venue: VenueId,
        /// Canonical symbol
        symbol: String,
        order_id: String,
        client_order_id: Option<String>,
        status: String,
        /// Authoritative cumulative filled qty reported by the venue on terminal close (when provided).
        filled_qty: Option<f64>,
    },
    StreamUp(VenueId),
    StreamDown {
        venue: VenueId,
        reason: String,
    },
}

#[derive(Debug, Clone)]
pub struct OrderTerminalSummary {
    pub terminal: bool,
    pub cum_filled_qty: f64,
    pub avg_px: f64,
    pub fee_usd: f64,
    pub is_maker: bool,
    pub ts_ms: i64,
}

#[derive(Debug, Clone)]
pub struct PlaceLimitReq {
    /// Canonical symbol (e.g. "ETH")
    pub symbol: String,
    pub side: Side,
    pub price: f64,
    pub qty: f64,
    pub policy: OrderPolicy,
    pub reduce_only: bool,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PacerStats {
    pub used_in_window: usize,
    pub max_per_window: usize,
    pub window_secs: u64,
    pub utilization_pct: f64,
    pub cooldown_remaining_ms: u64,
}

/// Shared-account safe venue interface.
/// NOTE: Intentionally omits global `cancel_all` so `perp-vol-rs` can NEVER cancel orders
/// belonging to `perp-arb-rs` or `perp-grid-rs` when sharing API accounts.
#[async_trait]
pub trait VolVenue: Send + Sync {
    fn venue_id(&self) -> VenueId;
    fn has_credentials(&self) -> bool;
    fn is_stream_healthy(&self) -> bool;
    fn pacer_stats(&self) -> PacerStats;

    /// Load or refresh market catalog into SharedSpecs (keyed by canonical symbol).
    async fn load_markets(&self) -> Result<Vec<InstrumentSpec>>;

    /// Fetch live BBO/mark via REST for canonical symbol.
    async fn fetch_bbo(&self, canonical_symbol: &str) -> Result<MarketBbo>;

    /// Fetch account equity, free margin, and ALL open positions (canonicalized).
    async fn fetch_account_snapshot(&self) -> Result<AccountSnapshot>;

    /// Fetch currently resting open orders (optional canonical symbol filter).
    async fn fetch_open_orders(&self, canonical_symbol: Option<&str>) -> Result<Vec<ExchangeOrder>>;

    /// Best-effort leverage configuration (called only on symbols owned by vol-engine).
    async fn set_leverage(&self, _canonical_symbol: &str, _leverage: u32) -> Result<()> {
        Ok(())
    }

    /// Place a single limit order (PostOnly / GTC / IOC).
    async fn place_limit(&self, req: PlaceLimitReq) -> SubmitOutcome;

    /// Cancel ONLY a single specific resting order owned by `perp-vol-rs`.
    async fn cancel_order(
        &self,
        canonical_symbol: &str,
        order_id: &str,
        client_order_id: Option<&str>,
    ) -> Result<()>;

    /// Whether this venue adapter supports authoritative REST per-order fill or terminal-state
    /// lookup (required for live Mode M5 crash/cancel safety).
    fn supports_order_fill_lookup(&self) -> bool {
        false
    }

    /// Query authoritative fills for a specific order (for post-cancel / restart reconciliation).
    /// - `Ok(Some(fills))`: authoritative fill list for this order (empty = confirmed 0 fills).
    /// - `Ok(None)`: venue does not implement per-order fill queries.
    /// - `Err(e)`: transient read error; caller must keep the order pending confirmation.
    async fn fetch_order_fills(
        &self,
        _canonical_symbol: &str,
        _order_id: &str,
        _client_order_id: Option<&str>,
    ) -> Result<Option<Vec<FillEvent>>> {
        Ok(None)
    }

    /// Query authoritative terminal order summary (cumulative filled qty & avg price) for venues
    /// exposing `/order/{id}` without individual trade-fill endpoints.
    async fn fetch_order_terminal_summary(
        &self,
        _canonical_symbol: &str,
        _order_id: &str,
        _client_order_id: Option<&str>,
    ) -> Result<Option<OrderTerminalSummary>> {
        Ok(None)
    }

    /// Spawn background WS tasks (public BBO + private fills/orders) for watched canonical symbols.
    async fn start_streams(
        self: Arc<Self>,
        canonical_symbols: Vec<String>,
        tx: mpsc::Sender<VenueEvent>,
        shutdown: watch::Receiver<bool>,
    );
}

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
                timestamps: VecDeque::new(),
                last_grant: None,
                cooldown_until: None,
            }),
        }
    }

    pub fn note_cooldown(&self, dur: Duration) {
        let mut st = self.state.lock();
        let until = Instant::now() + dur;
        st.cooldown_until = Some(match st.cooldown_until {
            Some(prev) if prev > until => prev,
            _ => until,
        });
    }

    pub fn stats(&self) -> PacerStats {
        let mut st = self.state.lock();
        let now = Instant::now();
        while let Some(&front) = st.timestamps.front() {
            if now.duration_since(front) >= self.window {
                st.timestamps.pop_front();
            } else {
                break;
            }
        }
        let used = st.timestamps.len();
        let cd_ms = st
            .cooldown_until
            .and_then(|u| u.checked_duration_since(now))
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        PacerStats {
            used_in_window: used,
            max_per_window: self.max_per_window,
            window_secs: self.window.as_secs(),
            utilization_pct: (used as f64 / self.max_per_window as f64) * 100.0,
            cooldown_remaining_ms: cd_ms,
        }
    }

    pub async fn acquire(&self) {
        loop {
            let sleep_for = {
                let mut st = self.state.lock();
                let now = Instant::now();
                if let Some(until) = st.cooldown_until {
                    if until > now {
                        Some(until - now)
                    } else {
                        st.cooldown_until = None;
                        None
                    }
                } else {
                    None
                }
                .or_else(|| {
                    while let Some(&front) = st.timestamps.front() {
                        if now.duration_since(front) >= self.window {
                            st.timestamps.pop_front();
                        } else {
                            break;
                        }
                    }
                    if st.timestamps.len() >= self.max_per_window {
                        let oldest = *st.timestamps.front().unwrap();
                        Some(self.window.saturating_sub(now.duration_since(oldest)))
                    } else if let Some(last) = st.last_grant {
                        let elapsed = now.duration_since(last);
                        if elapsed < self.min_spacing {
                            Some(self.min_spacing - elapsed)
                        } else {
                            st.timestamps.push_back(now);
                            st.last_grant = Some(now);
                            None
                        }
                    } else {
                        st.timestamps.push_back(now);
                        st.last_grant = Some(now);
                        None
                    }
                })
            };
            match sleep_for {
                Some(d) if !d.is_zero() => tokio::time::sleep(d).await,
                _ => return,
            }
        }
    }
}
