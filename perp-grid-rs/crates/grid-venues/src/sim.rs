use crate::traits::{
    GridVenue, PlaceLimitReq, PlaceNativeStopReq, SharedBbos, SharedSpecs, SubmitOutcome,
    VenueEvent,
};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use grid_core::{
    now_ms, AccountSnapshot, Candle, ExchangeOrder, FillEvent, InstrumentSpec, MarketBbo,
    MarketSnapshotMeta, OrderPolicy, PositionSnapshot, Side, VenueId,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, watch};

/// Deterministic in-memory simulated exchange for comprehensive offline end-to-end testing & dry-run demos.
pub struct SimVenue {
    venue_id: VenueId,
    has_creds: bool,
    specs: SharedSpecs,
    bbos: SharedBbos,
    inner: Mutex<SimState>,
    seq: AtomicU64,
    stream_up: AtomicBool,
    tx: Mutex<Option<mpsc::Sender<VenueEvent>>>,
}

struct SimState {
    equity_usd: f64,
    positions: HashMap<String, PositionSnapshot>,
    orders: HashMap<String, ExchangeOrder>,
    fail_reads: bool,
    max_ioc_fill_qty: Option<f64>,
}

impl SimVenue {
    pub fn new(specs: SharedSpecs, bbos: SharedBbos, initial_equity: f64) -> Self {
        Self::new_with_venue(
            VenueId::Sim,
            specs,
            bbos,
            initial_equity,
            "HYPE-USD",
            75.0,
            true,
        )
    }

    pub fn new_with_venue(
        venue_id: VenueId,
        specs: SharedSpecs,
        bbos: SharedBbos,
        initial_equity: f64,
        symbol: &str,
        initial_price: f64,
        has_creds: bool,
    ) -> Self {
        let sym = symbol.to_string();
        let base_asset = sym
            .trim_end_matches(".P")
            .trim_end_matches("-PERP")
            .trim_end_matches("-USD")
            .trim_end_matches("-USDC")
            .to_string();
        let spec = InstrumentSpec {
            venue: venue_id,
            symbol: sym.clone(),
            base_asset,
            quote_asset: "USD".into(),
            tick_size: 0.01,
            qty_step: 1e-4,
            price_decimals: 2,
            size_decimals: 4,
            min_qty: 0.001,
            min_notional: 10.0,
            max_leverage: 20,
            maker_fee_bps: 0.0,
            taker_fee_bps: 2.0,
            market_id: 1,
        };
        specs.write().insert((venue_id, sym.clone()), spec);
        bbos.write().insert(
            (venue_id, sym),
            MarketBbo {
                bid: (initial_price - 0.01).max(0.01),
                ask: initial_price + 0.01,
                mark: initial_price,
                ts_ms: now_ms(),
            },
        );
        Self {
            venue_id,
            has_creds,
            specs,
            bbos,
            inner: Mutex::new(SimState {
                equity_usd: initial_equity,
                positions: HashMap::new(),
                orders: HashMap::new(),
                fail_reads: false,
                max_ioc_fill_qty: None,
            }),
            seq: AtomicU64::new(1),
            stream_up: AtomicBool::new(true),
            tx: Mutex::new(None),
        }
    }

    pub fn set_position(&self, symbol: &str, qty: f64, entry_price: f64) {
        let mut s = self.inner.lock();
        if qty.abs() < 1e-12 {
            s.positions.remove(symbol);
        } else {
            s.positions.insert(
                symbol.to_string(),
                PositionSnapshot {
                    symbol: symbol.to_string(),
                    qty,
                    entry_price,
                    mark_price: entry_price,
                    unrealized_pnl: 0.0,
                    liquidation_price: None,
                    leverage: Some(10.0),
                },
            );
        }
    }

    pub fn set_stream_healthy(&self, healthy: bool) {
        self.stream_up.store(healthy, Ordering::Relaxed);
        if let Some(tx) = self.tx.lock().clone() {
            let ev = if healthy {
                VenueEvent::StreamUp(self.venue_id)
            } else {
                VenueEvent::StreamDown {
                    venue: self.venue_id,
                    reason: "sim_disconnect".into(),
                }
            };
            let _ = tx.try_send(ev);
        }
    }

    pub fn set_fail_reads(&self, fail: bool) {
        self.inner.lock().fail_reads = fail;
    }

    /// Cap each IOC order fill size (e.g. for deterministically testing partial flatten retries).
    pub fn set_max_ioc_fill_qty(&self, cap: Option<f64>) {
        self.inner.lock().max_ioc_fill_qty = cap;
    }

    /// Move simulated market price, triggering crossing limit orders and native stops!
    pub fn step_price(&self, symbol: &str, price: f64) -> Vec<FillEvent> {
        let bbo = MarketBbo {
            bid: (price - 0.01).max(0.01),
            ask: price + 0.01,
            mark: price,
            ts_ms: now_ms(),
        };
        self.bbos
            .write()
            .insert((self.venue_id, symbol.to_string()), bbo);

        let mut fills = Vec::new();
        let mut closed_events = Vec::new();
        {
            let mut st = self.inner.lock();
            let matching_ids: Vec<String> = st
                .orders
                .iter()
                .filter(|(_, o)| {
                    if o.symbol != symbol {
                        return false;
                    }
                    if o.is_stop {
                        let trig = o.trigger_price.unwrap_or(o.price);
                        match o.side {
                            Side::Sell => price <= trig,
                            Side::Buy => price >= trig,
                        }
                    } else {
                        match o.side {
                            Side::Buy => price <= o.price,
                            Side::Sell => price >= o.price,
                        }
                    }
                })
                .map(|(id, _)| id.clone())
                .collect();

            for oid in matching_ids {
                if let Some(o) = st.orders.remove(&oid) {
                    let fill_px = if o.is_stop { price } else { o.price };
                    let fill_qty = (o.qty - o.filled_qty).max(0.0);
                    let signed_delta = match o.side {
                        Side::Buy => fill_qty,
                        Side::Sell => -fill_qty,
                    };
                    apply_sim_position(&mut st, symbol, signed_delta, fill_px);
                    let fid = format!("sim-fill-{}", self.seq.fetch_add(1, Ordering::Relaxed));
                    fills.push(FillEvent {
                        venue: self.venue_id,
                        symbol: symbol.to_string(),
                        fill_id: fid,
                        order_id: o.order_id.clone(),
                        client_order_id: o.client_order_id.clone(),
                        side: o.side,
                        price: fill_px,
                        qty: fill_qty,
                        fee_usd: 0.0,
                        is_maker: !o.is_stop,
                        ts_ms: now_ms(),
                    });
                    closed_events.push(VenueEvent::OrderClosed {
                        venue: self.venue_id,
                        symbol: symbol.to_string(),
                        order_id: o.order_id,
                        client_order_id: o.client_order_id,
                        status: "filled".into(),
                    });
                }
            }
            if let Some(pos) = st.positions.get_mut(symbol) {
                pos.mark_price = price;
                pos.unrealized_pnl = (price - pos.entry_price) * pos.qty;
            }
        }

        if let Some(tx) = self.tx.lock().clone() {
            let _ = tx.try_send(VenueEvent::BboUpdated {
                venue: self.venue_id,
                symbol: symbol.to_string(),
                bbo,
            });
            for f in &fills {
                let _ = tx.try_send(VenueEvent::Fill(f.clone()));
            }
            for ev in closed_events {
                let _ = tx.try_send(ev);
            }
        }
        fills
    }
}

fn apply_sim_position(st: &mut SimState, symbol: &str, signed_delta: f64, px: f64) {
    let cur = st.positions.get(symbol).cloned().unwrap_or(PositionSnapshot {
        symbol: symbol.to_string(),
        qty: 0.0,
        entry_price: px,
        mark_price: px,
        unrealized_pnl: 0.0,
        liquidation_price: None,
        leverage: Some(10.0),
    });
    let new_qty = cur.qty + signed_delta;
    // Realized PnL when reducing
    if cur.qty * signed_delta < 0.0 {
        let closed = cur.qty.abs().min(signed_delta.abs());
        let sign = if cur.qty > 0.0 { 1.0 } else { -1.0 };
        st.equity_usd += sign * (px - cur.entry_price) * closed;
    }
    if new_qty.abs() < 1e-10 {
        st.positions.remove(symbol);
    } else {
        let new_entry = if cur.qty * new_qty > 0.0 && new_qty.abs() > cur.qty.abs() {
            (cur.entry_price * cur.qty.abs() + px * signed_delta.abs()) / new_qty.abs()
        } else if cur.qty * new_qty <= 0.0 {
            px
        } else {
            cur.entry_price
        };
        st.positions.insert(
            symbol.to_string(),
            PositionSnapshot {
                symbol: symbol.to_string(),
                qty: new_qty,
                entry_price: new_entry,
                mark_price: px,
                unrealized_pnl: (px - new_entry) * new_qty,
                liquidation_price: None,
                leverage: Some(10.0),
            },
        );
    }
}

#[async_trait]
impl GridVenue for SimVenue {
    fn venue_id(&self) -> VenueId {
        self.venue_id
    }

    fn has_credentials(&self) -> bool {
        self.has_creds
    }

    fn is_stream_healthy(&self) -> bool {
        self.stream_up.load(Ordering::Relaxed)
    }

    async fn load_markets(&self) -> Result<Vec<InstrumentSpec>> {
        let specs = self.specs.read();
        Ok(specs
            .iter()
            .filter(|((v, _), _)| *v == self.venue_id)
            .map(|(_, s)| s.clone())
            .collect())
    }

    async fn fetch_bbo(&self, symbol: &str) -> Result<MarketBbo> {
        if self.inner.lock().fail_reads {
            return Err(anyhow!("sim_read_error"));
        }
        self.bbos
            .read()
            .get(&(self.venue_id, symbol.to_string()))
            .copied()
            .ok_or_else(|| anyhow!("sim symbol not found: {symbol}"))
    }

    async fn fetch_candles(
        &self,
        symbol: &str,
        _interval: &str,
        limit: usize,
    ) -> Result<Vec<Candle>> {
        let base = self
            .bbos
            .read()
            .get(&(self.venue_id, symbol.to_string()))
            .map(|b| b.reference_price())
            .unwrap_or(75.0);
        let n = limit.clamp(24, 300);
        let now = now_ms();
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let phase = (i as f64 * 0.7).sin();
            let mid = base * (1.0 + 0.04 * phase);
            out.push(Candle {
                ts_ms: now - ((n - i) as i64) * 3_600_000,
                open: mid * 0.996,
                high: mid * 1.012,
                low: mid * 0.988,
                close: mid * 1.002,
                volume: 500.0,
            });
        }
        Ok(out)
    }

    async fn fetch_market_tickers(&self) -> Result<Vec<MarketSnapshotMeta>> {
        let ts = now_ms();
        let specs: Vec<InstrumentSpec> = self
            .specs
            .read()
            .iter()
            .filter(|((v, _), _)| *v == self.venue_id)
            .map(|(_, s)| s.clone())
            .collect();
        let bbos = self.bbos.read();
        Ok(specs
            .into_iter()
            .map(|sp| {
                let px = bbos
                    .get(&(self.venue_id, sp.symbol.clone()))
                    .map(|b| b.reference_price())
                    .unwrap_or(75.0);
                MarketSnapshotMeta {
                    venue: self.venue_id,
                    symbol: sp.symbol,
                    mark_price: px,
                    change_24h_pct: 1.2,
                    volume_24h_usd: 50_000_000.0,
                    funding_apr_pct: 10.0,
                    maker_fee_bps: sp.maker_fee_bps,
                    min_notional: sp.min_notional,
                    ts_ms: ts,
                }
            })
            .collect())
    }

    async fn fetch_account_snapshot(&self) -> Result<AccountSnapshot> {
        let st = self.inner.lock();
        if st.fail_reads {
            return Err(anyhow!("sim_read_error"));
        }
        let margin_used: f64 = st
            .positions
            .values()
            .map(|p| (p.qty.abs() * p.mark_price) / p.leverage.unwrap_or(10.0))
            .sum();
        let upnl: f64 = st.positions.values().map(|p| p.unrealized_pnl).sum();
        let equity = st.equity_usd + upnl;
        Ok(AccountSnapshot {
            venue: self.venue_id,
            equity_usd: equity,
            free_margin_usd: (equity - margin_used).max(0.0),
            margin_used_usd: margin_used,
            positions: st.positions.clone(),
            ts_ms: now_ms(),
        })
    }

    async fn fetch_open_orders(&self, symbol: Option<&str>) -> Result<Vec<ExchangeOrder>> {
        let st = self.inner.lock();
        if st.fail_reads {
            return Err(anyhow!("sim_read_error"));
        }
        Ok(st
            .orders
            .values()
            .filter(|o| symbol.map(|s| o.symbol == s).unwrap_or(true))
            .cloned()
            .collect())
    }

    async fn place_limit(&self, req: PlaceLimitReq) -> SubmitOutcome {
        let bbo = self
            .bbos
            .read()
            .get(&(self.venue_id, req.symbol.clone()))
            .copied()
            .unwrap_or_default();
        if req.policy == OrderPolicy::PostOnly && !req.is_ioc {
            let crosses = match req.side {
                Side::Buy => bbo.ask > 0.0 && req.price >= bbo.ask,
                Side::Sell => bbo.bid > 0.0 && req.price <= bbo.bid,
            };
            if crosses {
                return SubmitOutcome::post_only_cross(req.client_order_id);
            }
        }
        let oid = format!("sim-oid-{}", self.seq.fetch_add(1, Ordering::Relaxed));
        if req.is_ioc {
            let fill_px = if bbo.reference_price() > 0.0 {
                bbo.reference_price()
            } else {
                req.price
            };
            let mut st = self.inner.lock();
            let cur_pos = st.positions.get(&req.symbol).map(|p| p.qty).unwrap_or(0.0);
            let mut exec_qty = if req.reduce_only {
                let reduces = (cur_pos > 0.0 && req.side == Side::Sell)
                    || (cur_pos < 0.0 && req.side == Side::Buy);
                if !reduces {
                    return SubmitOutcome::err(req.client_order_id, "reduce_only_no_matching_position");
                }
                req.qty.min(cur_pos.abs())
            } else {
                req.qty
            };
            if let Some(cap) = st.max_ioc_fill_qty {
                exec_qty = exec_qty.min(cap.max(0.0));
            }
            if exec_qty <= 1e-12 {
                return SubmitOutcome::err(req.client_order_id, "sim_zero_ioc_liquidity");
            }
            let signed = match req.side {
                Side::Buy => exec_qty,
                Side::Sell => -exec_qty,
            };
            apply_sim_position(&mut st, &req.symbol, signed, fill_px);
            let mut out = SubmitOutcome::ok(oid, req.client_order_id);
            out.filled_qty = exec_qty;
            out.avg_px = Some(fill_px);
            return out;
        }
        let order = ExchangeOrder {
            venue: self.venue_id,
            symbol: req.symbol,
            order_id: oid.clone(),
            client_order_id: Some(req.client_order_id.clone()),
            side: req.side,
            price: req.price,
            qty: req.qty,
            filled_qty: 0.0,
            reduce_only: req.reduce_only,
            is_stop: false,
            trigger_price: None,
            status: "open".into(),
            ts_ms: now_ms(),
        };
        self.inner.lock().orders.insert(oid.clone(), order);
        SubmitOutcome::ok(oid, req.client_order_id)
    }

    async fn place_native_stop(&self, req: PlaceNativeStopReq) -> SubmitOutcome {
        let oid = format!("sim-stop-{}", self.seq.fetch_add(1, Ordering::Relaxed));
        let order = ExchangeOrder {
            venue: self.venue_id,
            symbol: req.symbol,
            order_id: oid.clone(),
            client_order_id: Some(req.client_order_id.clone()),
            side: req.side,
            price: req.trigger_price,
            qty: req.qty,
            filled_qty: 0.0,
            reduce_only: true,
            is_stop: true,
            trigger_price: Some(req.trigger_price),
            status: "open".into(),
            ts_ms: now_ms(),
        };
        self.inner.lock().orders.insert(oid.clone(), order);
        SubmitOutcome::ok(oid, req.client_order_id)
    }

    async fn cancel_order(
        &self,
        _symbol: &str,
        order_id: &str,
        _client_order_id: Option<&str>,
    ) -> Result<()> {
        self.inner.lock().orders.remove(order_id);
        Ok(())
    }

    async fn cancel_all(&self, symbol: Option<&str>) -> Result<()> {
        self.inner
            .lock()
            .orders
            .retain(|_, o| symbol.map(|s| o.symbol != s).unwrap_or(false));
        Ok(())
    }

    async fn start_streams(
        self: Arc<Self>,
        _symbols: Vec<String>,
        tx: mpsc::Sender<VenueEvent>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        *self.tx.lock() = Some(tx);
        let _ = shutdown.changed().await;
    }
}
