use crate::traits::{
    PacerStats, PlaceLimitReq, SharedBbos, SharedSpecs, SubmitOutcome, VenueEvent, VolVenue,
};
use anyhow::Result;
use async_trait::async_trait;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, watch};
use vol_core::{
    canonical_symbol, now_ms, AccountSnapshot, ExchangeOrder, FillEvent, InstrumentSpec, MarketBbo,
    OrderPolicy, PositionSnapshot, Side, VenueId,
};

#[derive(Debug)]
struct SimState {
    equity_usd: f64,
    positions: HashMap<String, PositionSnapshot>,
    open_orders: HashMap<String, ExchangeOrder>,
    /// Foreign positions injected to verify shared-account conflict guard
    foreign_positions: HashMap<String, f64>,
    /// Foreign resting orders injected to verify shared-account conflict guard
    foreign_orders: Vec<ExchangeOrder>,
    /// Optional artificial refusal of maker fills (for testing M2 chase timeout -> IOC escape)
    block_maker_fills: bool,
    /// Optional artificial cancel error/timeout injection (for testing M5 reliable stop cancel)
    fail_cancels: bool,
    /// Optional artificial open-order read failure (for testing cancel reconciliation failures)
    fail_open_orders: bool,
    /// Optional artificial order-fill query failure (for testing pending fill confirmation retries)
    fail_order_fills: bool,
    /// Optional toggle simulating a venue without per-order fill lookup (`Ok(None)`)
    unsupported_order_fills: bool,
    /// Authoritative fill history for `fetch_order_fills`
    recent_fills: Vec<FillEvent>,
    event_tx: Option<mpsc::Sender<VenueEvent>>,
}

/// Deterministic offline exchange simulator for full end-to-end testing of M1/M2/M4,
/// chase timeout IOC escapes, toxic hard-pulls, attribution accuracy, and shared-account conflict guards.
pub struct SimVenue {
    venue_id: VenueId,
    maker_fee_bps: f64,
    taker_fee_bps: f64,
    specs: SharedSpecs,
    bbos: SharedBbos,
    state: Arc<Mutex<SimState>>,
    stream_ok: Arc<AtomicBool>,
    seq: AtomicU64,
}

impl SimVenue {
    pub fn new(
        venue_id: VenueId,
        initial_equity_usd: f64,
        maker_fee_bps: f64,
        taker_fee_bps: f64,
        specs: SharedSpecs,
        bbos: SharedBbos,
    ) -> Self {
        Self {
            venue_id,
            maker_fee_bps,
            taker_fee_bps,
            specs,
            bbos,
            state: Arc::new(Mutex::new(SimState {
                equity_usd: initial_equity_usd,
                positions: HashMap::new(),
                open_orders: HashMap::new(),
                foreign_positions: HashMap::new(),
                foreign_orders: Vec::new(),
                block_maker_fills: false,
                fail_cancels: false,
                fail_open_orders: false,
                fail_order_fills: false,
                unsupported_order_fills: false,
                recent_fills: Vec::new(),
                event_tx: None,
            })),
            stream_ok: Arc::new(AtomicBool::new(true)),
            seq: AtomicU64::new(1),
        }
    }

    pub fn set_block_maker_fills(&self, blocked: bool) {
        self.state.lock().block_maker_fills = blocked;
    }

    pub fn set_fail_cancels(&self, fail: bool) {
        self.state.lock().fail_cancels = fail;
    }

    pub fn set_fail_open_orders(&self, fail: bool) {
        self.state.lock().fail_open_orders = fail;
    }

    pub fn set_fail_order_fills(&self, fail: bool) {
        self.state.lock().fail_order_fills = fail;
    }

    pub fn set_unsupported_order_fills(&self, unsupported: bool) {
        self.state.lock().unsupported_order_fills = unsupported;
    }

    pub fn inject_foreign_position(&self, symbol: &str, qty: f64) {
        let c = canonical_symbol(symbol);
        if qty.abs() < 1e-12 {
            self.state.lock().foreign_positions.remove(&c);
        } else {
            self.state.lock().foreign_positions.insert(c, qty);
        }
    }

    pub fn inject_foreign_order(&self, symbol: &str, order_id: &str, side: Side, price: f64, qty: f64) {
        self.state.lock().foreign_orders.push(ExchangeOrder {
            venue: self.venue_id,
            symbol: canonical_symbol(symbol),
            order_id: order_id.to_string(),
            client_order_id: Some(format!("foreign_{order_id}")),
            side,
            price,
            qty,
            filled_qty: 0.0,
            reduce_only: false,
            status: "open".into(),
            ts_ms: now_ms(),
        });
    }

    /// Push a simulated BBO tick and match any crossing/touched resting PostOnly orders (unless blocked).
    pub fn push_bbo(&self, symbol: &str, bid: f64, ask: f64, funding_rate_hourly: f64) {
        let canon = canonical_symbol(symbol);
        let bbo = MarketBbo {
            bid,
            ask,
            bid_size: 25.0,
            ask_size: 25.0,
            mark: 0.5 * (bid + ask),
            funding_rate_hourly,
            ts_ms: now_ms(),
        };
        self.bbos.write().insert((self.venue_id, canon.clone()), bbo);

        let (tx, fills) = {
            let mut st = self.state.lock();
            let mut triggered = Vec::new();
            if !st.block_maker_fills {
                let to_fill: Vec<String> = st
                    .open_orders
                    .iter()
                    .filter(|(_, o)| {
                        o.symbol == canon
                            && match o.side {
                                // Resting Buy fills if market trades at or below our bid (or touches top of book)
                                Side::Buy => bid <= o.price + 1e-9,
                                // Resting Sell fills if market trades at or above our ask
                                Side::Sell => ask >= o.price - 1e-9,
                            }
                    })
                    .map(|(id, _)| id.clone())
                    .collect();

                for oid in to_fill {
                    if let Some(o) = st.open_orders.remove(&oid) {
                        let fill_px = o.price;
                        let fee = fill_px * o.qty * (self.maker_fee_bps / 10_000.0);
                        st.equity_usd -= fee;
                        Self::apply_position_fill(&mut st, self.venue_id, &o.symbol, o.side, o.qty, fill_px);
                        let tid = format!("sim:{}:{}", self.venue_id, self.seq.fetch_add(1, Ordering::Relaxed));
                        let fill = FillEvent {
                            venue: self.venue_id,
                            symbol: o.symbol,
                            trade_id: tid,
                            order_id: o.order_id,
                            client_order_id: o.client_order_id,
                            side: o.side,
                            price: fill_px,
                            qty: o.qty,
                            fee_usd: fee,
                            is_maker: true,
                            ts_ms: now_ms(),
                        };
                        st.recent_fills.push(fill.clone());
                        triggered.push(fill);
                    }
                }
            }
            (st.event_tx.clone(), triggered)
        };

        if let Some(tx) = tx {
            let _ = tx.try_send(VenueEvent::BboUpdated {
                venue: self.venue_id,
                symbol: canon,
                bbo,
            });
            for f in fills {
                let _ = tx.try_send(VenueEvent::Fill(f));
            }
        }
    }

    /// Force-fill any resting orders on a symbol (deterministic helper for unit/integration tests).
    pub fn force_fill_resting(&self, symbol: &str) -> Vec<FillEvent> {
        let canon = canonical_symbol(symbol);
        let (tx, fills) = {
            let mut st = self.state.lock();
            if st.block_maker_fills {
                return Vec::new();
            }
            let ids: Vec<String> = st
                .open_orders
                .iter()
                .filter(|(_, o)| o.symbol == canon)
                .map(|(id, _)| id.clone())
                .collect();
            let mut out = Vec::new();
            for oid in ids {
                if let Some(o) = st.open_orders.remove(&oid) {
                    let fee = o.price * o.qty * (self.maker_fee_bps / 10_000.0);
                    st.equity_usd -= fee;
                    Self::apply_position_fill(&mut st, self.venue_id, &o.symbol, o.side, o.qty, o.price);
                    let tid = format!("sim:{}:{}", self.venue_id, self.seq.fetch_add(1, Ordering::Relaxed));
                    let fill = FillEvent {
                        venue: self.venue_id,
                        symbol: o.symbol,
                        trade_id: tid,
                        order_id: o.order_id,
                        client_order_id: o.client_order_id,
                        side: o.side,
                        price: o.price,
                        qty: o.qty,
                        fee_usd: fee,
                        is_maker: true,
                        ts_ms: now_ms(),
                    };
                    st.recent_fills.push(fill.clone());
                    out.push(fill);
                }
            }
            (st.event_tx.clone(), out)
        };
        if let Some(tx) = tx {
            for f in &fills {
                let _ = tx.try_send(VenueEvent::Fill(f.clone()));
            }
        }
        fills
    }

    fn apply_position_fill(
        st: &mut SimState,
        venue: VenueId,
        symbol: &str,
        side: Side,
        qty: f64,
        price: f64,
    ) {
        let delta = qty * side.sign();
        let entry = st
            .positions
            .entry(symbol.to_string())
            .or_insert_with(|| PositionSnapshot {
                venue,
                symbol: symbol.to_string(),
                qty: 0.0,
                entry_price: price,
                mark_price: price,
                unrealized_pnl: 0.0,
                liq_price: None,
                leverage: 5.0,
            });
        let old_q = entry.qty;
        let new_q = old_q + delta;
        if old_q.abs() > 1e-12 && old_q.signum() != delta.signum() {
            let closed = old_q.abs().min(qty);
            let rpnl = (price - entry.entry_price) * closed * old_q.signum();
            st.equity_usd += rpnl;
        }
        if new_q.abs() < 1e-10 {
            st.positions.remove(symbol);
        } else {
            if old_q.abs() < 1e-12 || old_q.signum() == delta.signum() {
                let tot = old_q.abs() + qty;
                entry.entry_price = (entry.entry_price * old_q.abs() + price * qty) / tot;
            } else if new_q.signum() != old_q.signum() {
                entry.entry_price = price;
            }
            entry.qty = new_q;
            entry.mark_price = price;
        }
    }

    pub fn open_order_count(&self) -> usize {
        self.state.lock().open_orders.len()
    }
}

#[async_trait]
impl VolVenue for SimVenue {
    fn venue_id(&self) -> VenueId {
        self.venue_id
    }

    fn has_credentials(&self) -> bool {
        true
    }

    fn is_stream_healthy(&self) -> bool {
        self.stream_ok.load(Ordering::Relaxed)
    }

    fn pacer_stats(&self) -> PacerStats {
        PacerStats {
            used_in_window: 0,
            max_per_window: 100,
            window_secs: 10,
            utilization_pct: 0.0,
            cooldown_remaining_ms: 0,
        }
    }

    async fn load_markets(&self) -> Result<Vec<InstrumentSpec>> {
        let catalog = [
            ("ETH", 0.05, 0.001, 2, 3, 3000.0, 0.000010),
            ("SOL", 0.01, 0.01, 2, 2, 180.0, 0.000015),
            ("XRP", 0.0001, 1.0, 4, 0, 2.20, 0.000008),
            ("BTC", 0.5, 0.0001, 1, 4, 95000.0, 0.000012),
        ];
        let mut out = Vec::new();
        let mut sg = self.specs.write();
        let mut bg = self.bbos.write();
        let ts = now_ms();
        for (idx, (sym, tick, step, pd, sd, mid, fr)) in catalog.iter().enumerate() {
            let spec = InstrumentSpec {
                venue: self.venue_id,
                symbol: (*sym).to_string(),
                venue_symbol: self.venue_id.native_symbol(sym),
                market_id: (idx + 1) as i64,
                tick_size: *tick,
                qty_step: *step,
                price_decimals: *pd,
                size_decimals: *sd,
                min_qty: *step,
                min_notional: 5.0,
                max_leverage: 20.0,
                maker_fee_bps: self.maker_fee_bps,
                taker_fee_bps: self.taker_fee_bps,
            };
            sg.insert((self.venue_id, (*sym).to_string()), spec.clone());
            out.push(spec);
            bg.entry((self.venue_id, (*sym).to_string())).or_insert(MarketBbo {
                bid: mid - tick,
                ask: mid + tick,
                bid_size: 25.0,
                ask_size: 25.0,
                mark: *mid,
                funding_rate_hourly: *fr,
                ts_ms: ts,
            });
        }
        Ok(out)
    }

    async fn fetch_bbo(&self, sym: &str) -> Result<MarketBbo> {
        let c = canonical_symbol(sym);
        self.bbos
            .read()
            .get(&(self.venue_id, c.clone()))
            .copied()
            .ok_or_else(|| anyhow::anyhow!("sim bbo missing for {c}"))
    }

    async fn fetch_account_snapshot(&self) -> Result<AccountSnapshot> {
        let st = self.state.lock();
        let mut positions: Vec<PositionSnapshot> = st.positions.values().cloned().collect();
        for (sym, &fqty) in &st.foreign_positions {
            if let Some(p) = positions.iter_mut().find(|p| &p.symbol == sym) {
                p.qty += fqty;
            } else {
                let mark = self
                    .bbos
                    .read()
                    .get(&(self.venue_id, sym.clone()))
                    .map(|b| b.mid())
                    .unwrap_or(100.0);
                positions.push(PositionSnapshot {
                    venue: self.venue_id,
                    symbol: sym.clone(),
                    qty: fqty,
                    entry_price: mark,
                    mark_price: mark,
                    unrealized_pnl: 0.0,
                    liq_price: None,
                    leverage: 5.0,
                });
            }
        }
        let margin_used: f64 = positions
            .iter()
            .map(|p| p.qty.abs() * p.mark_price / p.leverage.max(1.0))
            .sum();
        Ok(AccountSnapshot {
            venue: self.venue_id,
            equity_usd: st.equity_usd,
            free_margin_usd: (st.equity_usd - margin_used).max(0.0),
            margin_used_usd: margin_used,
            positions,
            ts_ms: now_ms(),
        })
    }

    async fn fetch_open_orders(&self, sym_filter: Option<&str>) -> Result<Vec<ExchangeOrder>> {
        let st = self.state.lock();
        if st.fail_open_orders {
            return Err(anyhow::anyhow!("sim_open_orders_read_error"));
        }
        let target = sym_filter.map(canonical_symbol);
        let mut out: Vec<ExchangeOrder> = st
            .open_orders
            .values()
            .chain(st.foreign_orders.iter())
            .cloned()
            .collect();
        if let Some(t) = target {
            out.retain(|o| o.symbol == t);
        }
        Ok(out)
    }

    async fn place_limit(&self, req: PlaceLimitReq) -> SubmitOutcome {
        let canon = canonical_symbol(&req.symbol);
        let bbo = match self.bbos.read().get(&(self.venue_id, canon.clone())).copied() {
            Some(b) => b,
            None => return SubmitOutcome::err(req.client_order_id, "sim missing bbo"),
        };
        let oid = format!(
            "sim_ord_{}_{}",
            self.venue_id,
            self.seq.fetch_add(1, Ordering::Relaxed)
        );

        let crosses = match req.side {
            Side::Buy => req.price >= bbo.ask - 1e-12,
            Side::Sell => req.price <= bbo.bid + 1e-12,
        };

        if req.policy == OrderPolicy::PostOnly && crosses {
            return SubmitOutcome::post_only_cross(req.client_order_id);
        }

        if req.policy == OrderPolicy::Ioc || crosses {
            let fill_px = match req.side {
                Side::Buy => bbo.ask,
                Side::Sell => bbo.bid,
            };
            let fee = fill_px * req.qty * (self.taker_fee_bps / 10_000.0);
            let tid = format!("sim_ioc_{}_{}", self.venue_id, self.seq.fetch_add(1, Ordering::Relaxed));
            let fill = FillEvent {
                venue: self.venue_id,
                symbol: canon.clone(),
                trade_id: tid,
                order_id: oid.clone(),
                client_order_id: Some(req.client_order_id.clone()),
                side: req.side,
                price: fill_px,
                qty: req.qty,
                fee_usd: fee,
                is_maker: false,
                ts_ms: now_ms(),
            };
            let tx = {
                let mut st = self.state.lock();
                st.equity_usd -= fee;
                Self::apply_position_fill(&mut st, self.venue_id, &canon, req.side, req.qty, fill_px);
                st.recent_fills.push(fill.clone());
                st.event_tx.clone()
            };
            if let Some(tx) = tx {
                let _ = tx.try_send(VenueEvent::Fill(fill));
            }
            let mut out = SubmitOutcome::ok(oid, req.client_order_id);
            out.filled_qty = req.qty;
            out.avg_px = Some(fill_px);
            return out;
        }

        // Rest passive PostOnly/GTC order on book
        let ord = ExchangeOrder {
            venue: self.venue_id,
            symbol: canon,
            order_id: oid.clone(),
            client_order_id: Some(req.client_order_id.clone()),
            side: req.side,
            price: req.price,
            qty: req.qty,
            filled_qty: 0.0,
            reduce_only: req.reduce_only,
            status: "open".into(),
            ts_ms: now_ms(),
        };
        self.state.lock().open_orders.insert(oid.clone(), ord);
        SubmitOutcome::ok(oid, req.client_order_id)
    }

    async fn cancel_order(
        &self,
        _sym: &str,
        order_id: &str,
        _client_order_id: Option<&str>,
    ) -> Result<()> {
        let (removed, tx) = {
            let mut st = self.state.lock();
            if st.fail_cancels {
                return Err(anyhow::anyhow!("sim_cancel_error"));
            }
            let removed = st.open_orders.remove(order_id);
            (removed, st.event_tx.clone())
        };
        if let Some(ord) = removed {
            if let Some(tx) = tx {
                let _ = tx.try_send(VenueEvent::OrderClosed {
                    venue: self.venue_id,
                    symbol: ord.symbol,
                    order_id: ord.order_id,
                    client_order_id: ord.client_order_id,
                    status: "canceled".into(),
                    filled_qty: Some(ord.filled_qty),
                });
            }
        }
        Ok(())
    }

    fn supports_order_fill_lookup(&self) -> bool {
        !self.state.lock().unsupported_order_fills
    }

    async fn fetch_order_fills(
        &self,
        canonical_symbol_in: &str,
        order_id: &str,
        client_order_id: Option<&str>,
    ) -> Result<Option<Vec<FillEvent>>> {
        let st = self.state.lock();
        if st.fail_order_fills {
            return Err(anyhow::anyhow!("sim_order_fills_read_error"));
        }
        if st.unsupported_order_fills {
            return Ok(None);
        }
        let target_sym = canonical_symbol(canonical_symbol_in);
        let matched = st
            .recent_fills
            .iter()
            .filter(|f| {
                f.symbol == target_sym
                    && (f.order_id == order_id
                        || client_order_id
                            .map(|c| !c.is_empty() && f.client_order_id.as_deref() == Some(c))
                            .unwrap_or(false))
            })
            .cloned()
            .collect();
        Ok(Some(matched))
    }

    async fn start_streams(
        self: Arc<Self>,
        _canonical_symbols: Vec<String>,
        tx: mpsc::Sender<VenueEvent>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        self.state.lock().event_tx = Some(tx.clone());
        self.stream_ok.store(true, Ordering::Relaxed);
        let _ = tx.send(VenueEvent::StreamUp(self.venue_id)).await;
        while !*shutdown.borrow() {
            if shutdown.changed().await.is_err() {
                break;
            }
        }
    }
}
