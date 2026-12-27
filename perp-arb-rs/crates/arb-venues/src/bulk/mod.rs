pub mod signer;

use crate::traits::{
    ExchangeAdapter, FillDeduper, MakerOrderReq, MarketEvent, ModifyOrderReq, PrivateEvent,
    SharedBooks, SharedSpecs, SubmitOutcome, TakerOrderReq, TakerOutcome,
};
use anyhow::{anyhow, Result};
use arb_core::{
    now_us, AccountSnapshot, FillEvent, FundingUpdate, InstrumentSpec, OrderBook, OrderStatus,
    Side, VenueId, VenuePosition,
};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use reqwest::Client;
use serde_json::{json, Value};
use signer::{BulkSigner, BulkTif};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

pub const BULK_MAINNET_REST: &str = "https://mainnet-api1.bulk.trade";
pub const BULK_MAINNET_WS: &str = "wss://mainnet-ws1.bulk.trade";

pub fn bulk_canonical_symbol(raw: &str) -> String {
    let s = raw.trim().to_uppercase();
    let stripped = ["-USD", "-USDT", "-USDC", "-PERP"]
        .iter()
        .find_map(|suf| s.strip_suffix(suf))
        .unwrap_or(&s);
    match stripped {
        // Bulk lists SpaceX pre-IPO under SPACEX-USD at exact 1:1 mark-price scale with Arcus/Lighter/PopDEX SPCX
        "SPACEX" => "SPCX".to_string(),
        other => other.to_string(),
    }
}

#[derive(Debug, Clone)]
pub struct BulkTickerData {
    pub canonical_symbol: String,
    pub native_symbol: String,
    pub funding_rate_1h: f64,
    pub quote_volume_24h: f64,
    pub mark_price: f64,
}

pub async fn fetch_bulk_exchange_info(http: &Client) -> Result<Vec<Value>> {
    let v: Value = http
        .get(format!("{BULK_MAINNET_REST}/api/v1/exchangeInfo"))
        .send()
        .await?
        .json()
        .await?;
    v.as_array()
        .cloned()
        .ok_or_else(|| anyhow!("bulk exchangeInfo not array"))
}

pub async fn fetch_bulk_ticker(http: &Client, native_sym: &str) -> Option<BulkTickerData> {
    let v: Value = http
        .get(format!("{BULK_MAINNET_REST}/api/v1/ticker/{native_sym}"))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let fr = j_f64(v.get("fundingRate"));
    let vol = j_f64(v.get("quoteVolume"));
    let mark = j_f64(v.get("markPrice").or_else(|| v.get("lastPrice")));
    Some(BulkTickerData {
        canonical_symbol: bulk_canonical_symbol(native_sym),
        native_symbol: native_sym.to_string(),
        funding_rate_1h: fr,
        quote_volume_24h: vol,
        mark_price: mark,
    })
}

pub struct BulkAdapter {
    http: Client,
    owner: Option<String>,
    signer: Option<Arc<BulkSigner>>,
    books: SharedBooks,
    specs: SharedSpecs,
    market_tx: mpsc::UnboundedSender<MarketEvent>,
    private_tx: mpsc::UnboundedSender<PrivateEvent>,
    ws_ready: Arc<AtomicBool>,
    deduper: Arc<Mutex<FillDeduper>>,
    /// Tracks ONLY orders created by `perp-arb-rs` (`order_id -> (canonical_symbol, client_order_id)`).
    /// Ensures `cancel_all` NEVER disturbs co-located `perp-grid-rs` / `perp-vol-rs` orders on the shared Bulk account!
    owned_orders: Arc<Mutex<HashMap<String, (String, String)>>>,
    /// Opt-in public `trades` WS subscription (used by `hl-mm` shadow fill simulator).
    subscribe_trades: bool,
}

impl BulkAdapter {
    pub fn new(
        owner: Option<String>,
        signer: Option<Arc<BulkSigner>>,
        books: SharedBooks,
        specs: SharedSpecs,
        market_tx: mpsc::UnboundedSender<MarketEvent>,
        private_tx: mpsc::UnboundedSender<PrivateEvent>,
    ) -> Result<Self> {
        let http = Client::builder()
            .timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(8)
            .build()?;
        let effective_owner = owner
            .filter(|s| !s.trim().is_empty())
            .or_else(|| signer.as_ref().map(|s| s.pubkey_b58.clone()));
        Ok(Self {
            http,
            owner: effective_owner,
            signer,
            books,
            specs,
            market_tx,
            private_tx,
            ws_ready: Arc::new(AtomicBool::new(false)),
            deduper: Arc::new(Mutex::new(FillDeduper::new(4096))),
            owned_orders: Arc::new(Mutex::new(HashMap::new())),
            subscribe_trades: false,
        })
    }

    pub fn with_public_trades(mut self, enabled: bool) -> Self {
        self.subscribe_trades = enabled;
        self
    }

    fn native_sym(&self, canonical: &str) -> String {
        if let Some(sp) = self
            .specs
            .read()
            .get(&(VenueId::Bulk, canonical.to_uppercase()))
        {
            return sp.venue_symbol.clone();
        }
        let u = canonical.trim().to_uppercase();
        if u.contains('-') {
            u
        } else {
            format!("{u}-USD")
        }
    }

    pub async fn load_markets(&self, tracked: &[(String, Option<String>)]) -> Result<()> {
        let rows = fetch_bulk_exchange_info(&self.http).await?;
        let mut wanted: HashMap<String, String> = HashMap::new();
        for (canon, ovr) in tracked {
            let cu = canon.to_uppercase();
            let native = ovr
                .as_deref()
                .map(|s| s.to_uppercase())
                .unwrap_or_else(|| match cu.as_str() {
                    "SPCX" => "SPACEX-USD".to_string(),
                    _ => format!("{cu}-USD"),
                });
            wanted.insert(native, cu);
        }

        let mut loaded = 0usize;
        for (idx, row) in rows.iter().enumerate() {
            if row.get("status").and_then(|v| v.as_str()) != Some("TRADING") {
                continue;
            }
            let Some(native) = row.get("symbol").and_then(|v| v.as_str()) else {
                continue;
            };
            let nu = native.to_uppercase();
            let canon = wanted
                .get(&nu)
                .cloned()
                .unwrap_or_else(|| bulk_canonical_symbol(native));
            if !wanted.is_empty() && !wanted.contains_key(&nu) {
                continue;
            }
            let tick = j_f64(row.get("tickSize"));
            let step = j_f64(row.get("sizeIncrement"));
            let min_notional = j_f64(row.get("minNotional")).max(5.0);
            let max_lev = j_f64(row.get("maxLeverage")).max(1.0);
            let pd = row
                .get("pricePrecision")
                .and_then(|v| v.as_u64())
                .unwrap_or(2) as u32;
            let sd = row
                .get("sizeDecimals")
                .and_then(|v| v.as_u64())
                .unwrap_or(8) as u32;
            if tick <= 0.0 || step <= 0.0 {
                continue;
            }
            let spec = InstrumentSpec {
                venue: VenueId::Bulk,
                symbol: canon.clone(),
                venue_symbol: native.to_string(),
                market_id: idx as i64,
                price_decimals: pd,
                size_decimals: sd,
                tick_size: tick,
                step_size: step,
                min_base: step,
                min_notional,
                maker_fee_bps: 0.0, // Bulk 0.00 bp Maker across all tiers!
                taker_fee_bps: 3.5,
                max_leverage: max_lev,
                use_hl_sigfig: false,
                tick_tiers: Vec::new(),
            };
            self.specs.write().insert((VenueId::Bulk, canon.clone()), spec);
            self.books
                .write()
                .entry((VenueId::Bulk, canon))
                .or_insert_with(OrderBook::new);
            loaded += 1;
        }
        info!("[bulk] loaded {loaded} active TRADING specs");
        Ok(())
    }

    pub fn spawn_streams(
        self: &Arc<Self>,
        canonical_symbols: Vec<String>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut backoff = Duration::from_secs(1);
            loop {
                if *shutdown.borrow() {
                    break;
                }
                match tokio_tungstenite::connect_async(BULK_MAINNET_WS).await {
                    Ok((ws, _)) => {
                        backoff = Duration::from_secs(1);
                        let (mut write, mut read) = ws.split();
                        let mut subs = Vec::new();
                        if let Some(owner) = this.owner.as_deref() {
                            subs.push(json!({"type": "account", "user": owner}));
                        }
                        for sym in &canonical_symbols {
                            let native = this.native_sym(sym);
                            subs.push(json!({"type": "l2Snapshot", "symbol": native, "nlevels": 5}));
                            subs.push(json!({"type": "ticker", "symbol": native}));
                            if this.subscribe_trades {
                                subs.push(json!({"type": "trades", "symbol": native}));
                            }
                        }
                        if !subs.is_empty() {
                            let sub_msg = json!({"method": "subscribe", "subscription": subs});
                            if let Err(e) = write.send(Message::Text(sub_msg.to_string())).await {
                                warn!("[bulk] WS subscribe failed: {e}");
                                continue;
                            }
                        }
                        this.ws_ready.store(true, Ordering::Relaxed);
                        let _ = this.market_tx.send(MarketEvent::StreamUp(VenueId::Bulk));
                        let _ = this.private_tx.send(PrivateEvent::StreamReady(VenueId::Bulk));
                        info!("[bulk] WS connected ({} topics)", subs.len());

                        let mut ping = tokio::time::interval(Duration::from_secs(20));
                        ping.tick().await;
                        loop {
                            tokio::select! {
                                _ = shutdown.changed() => {
                                    if *shutdown.borrow() {
                                        this.ws_ready.store(false, Ordering::Relaxed);
                                        return;
                                    }
                                }
                                _ = ping.tick() => {
                                    if write.send(Message::Ping(vec![])).await.is_err() {
                                        break;
                                    }
                                }
                                msg = read.next() => {
                                    match msg {
                                        Some(Ok(Message::Text(txt))) => {
                                            if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                                                this.handle_ws_frame(&val);
                                            }
                                        }
                                        Some(Ok(Message::Ping(p))) => {
                                            let _ = write.send(Message::Pong(p)).await;
                                        }
                                        Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                                        _ => {}
                                    }
                                }
                            }
                        }
                        this.ws_ready.store(false, Ordering::Relaxed);
                        let _ = this.market_tx.send(MarketEvent::StreamDown(VenueId::Bulk));
                        let _ = this.private_tx.send(PrivateEvent::StreamDown(VenueId::Bulk));
                    }
                    Err(e) => {
                        warn!("[bulk] WS connect error: {e}; retrying in {:?}", backoff);
                    }
                }
                tokio::select! {
                    _ = tokio::time::sleep(backoff) => {}
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            break;
                        }
                    }
                }
                backoff = (backoff * 2).min(Duration::from_secs(30));
            }
        });
    }

    fn handle_ws_frame(&self, val: &Value) {
        let data = val.get("data").unwrap_or(val);
        let now = now_us();

        // 1. L2 Snapshot: full top-5 bids & asks into fixed-point OrderBook
        if let Some(book) = data.get("book") {
            if let Some(raw_sym) = book.get("symbol").and_then(|v| v.as_str()) {
                let canon = bulk_canonical_symbol(raw_sym);
                if let Some(levels) = book.get("levels").and_then(|v| v.as_array()) {
                    let bids: Vec<(f64, f64)> = levels
                        .first()
                        .and_then(|b| b.as_array())
                        .map(|arr| {
                            arr.iter()
                                .map(|l| (j_f64(l.get("px")), j_f64(l.get("sz"))))
                                .filter(|&(p, q)| p > 0.0 && q > 0.0)
                                .collect()
                        })
                        .unwrap_or_default();
                    let asks: Vec<(f64, f64)> = levels
                        .get(1)
                        .and_then(|a| a.as_array())
                        .map(|arr| {
                            arr.iter()
                                .map(|l| (j_f64(l.get("px")), j_f64(l.get("sz"))))
                                .filter(|&(p, q)| p > 0.0 && q > 0.0)
                                .collect()
                        })
                        .unwrap_or_default();
                    if !bids.is_empty() && !asks.is_empty() {
                        let mut books = self.books.write();
                        let ob = books
                            .entry((VenueId::Bulk, canon.clone()))
                            .or_insert_with(OrderBook::new);
                        ob.apply_snapshot(bids, asks, 0);
                        drop(books);
                        let _ = self.market_tx.send(MarketEvent::BookUpdated {
                            venue: VenueId::Bulk,
                            symbol: canon,
                            recv_ts_us: now,
                        });
                    }
                }
            }
        }

        // 2. Ticker updates: funding rate & mark price
        if let Some(t) = data.get("ticker").or_else(|| {
            if val.get("type").and_then(|v| v.as_str()) == Some("ticker") {
                Some(data)
            } else {
                None
            }
        }) {
            if let Some(raw_sym) = t.get("symbol").and_then(|v| v.as_str()) {
                let canon = bulk_canonical_symbol(raw_sym);
                let mark = j_f64(t.get("markPrice").or_else(|| t.get("lastPrice")));
                let fr = j_f64(t.get("fundingRate"));
                let _ = self.market_tx.send(MarketEvent::Funding(FundingUpdate {
                    venue: VenueId::Bulk,
                    symbol: canon,
                    hourly_rate: fr,
                    mark_px: if mark > 0.0 { Some(mark) } else { None },
                    recv_ts_us: now,
                }));
            }
        }

        // 2b. Public trade prints (opt-in via `with_public_trades(true)` for shadow simulation)
        if val.get("type").and_then(|v| v.as_str()) == Some("trades") {
            let topic_sym = val
                .get("topic")
                .and_then(|v| v.as_str())
                .and_then(|t| t.strip_prefix("trades."));
            if let Some(trades) = data.get("trades").and_then(|v| v.as_array()) {
                for tr in trades {
                    let raw_sym = tr
                        .get("s")
                        .or_else(|| tr.get("symbol"))
                        .and_then(|v| v.as_str())
                        .or(topic_sym)
                        .unwrap_or("");
                    if raw_sym.is_empty() {
                        continue;
                    }
                    let px = j_f64(tr.get("px").or_else(|| tr.get("price")));
                    let qty = j_f64(tr.get("sz").or_else(|| tr.get("size")));
                    let side = match tr.get("side") {
                        Some(Value::Bool(b)) => {
                            if *b { Side::Buy } else { Side::Sell }
                        }
                        Some(Value::String(s)) => {
                            if s.eq_ignore_ascii_case("B") || s.eq_ignore_ascii_case("BUY") {
                                Side::Buy
                            } else {
                                Side::Sell
                            }
                        }
                        _ => continue,
                    };
                    let ts_ms = tr
                        .get("time")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(now / 1000);
                    if px > 0.0 && qty > 0.0 {
                        let _ = self.market_tx.send(MarketEvent::Trade {
                            venue: VenueId::Bulk,
                            symbol: bulk_canonical_symbol(raw_sym),
                            side,
                            price: px,
                            qty,
                            ts_ms,
                            recv_ts_us: now,
                        });
                    }
                }
            }
        }

        // 3. Private account fills
        let fills_arr = data
            .get("fills")
            .and_then(|v| v.as_array())
            .cloned()
            .or_else(|| {
                if data.get("tradeId").is_some() && data.get("orderId").is_some() {
                    Some(vec![data.clone()])
                } else {
                    None
                }
            });
        if let Some(fills) = fills_arr {
            for f in fills {
                if f.get("iso").and_then(|v| v.as_bool()).unwrap_or(false) {
                    continue;
                }
                let tid = f
                    .get("tradeId")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let oid = f
                    .get("orderId")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let raw_sym = f
                    .get("symbol")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if tid.is_empty() || oid.is_empty() || raw_sym.is_empty() {
                    continue;
                }
                if !self.deduper.lock().insert_if_new(format!("bulk:{tid}")) {
                    continue;
                }
                let is_buy = f.get("isBuy").and_then(|v| v.as_bool()).unwrap_or(true);
                let qty = j_f64(f.get("size")).abs();
                let px = j_f64(f.get("price"));
                let fee = -j_f64(f.get("fee")); // Bulk WS fee is negative for expense
                let maker = f.get("maker").and_then(|v| v.as_bool()).unwrap_or(true);
                if qty <= 0.0 || px <= 0.0 {
                    continue;
                }
                let cloid = self
                    .owned_orders
                    .lock()
                    .get(&oid)
                    .map(|(_, c)| c.clone())
                    .unwrap_or_else(|| oid.clone());
                let _ = self.private_tx.send(PrivateEvent::Fill(FillEvent {
                    venue: VenueId::Bulk,
                    symbol: bulk_canonical_symbol(raw_sym),
                    order_id: oid,
                    client_order_id: cloid,
                    trade_id: tid,
                    side: if is_buy { Side::Buy } else { Side::Sell },
                    qty_delta: qty,
                    price: px,
                    fee_usd: fee,
                    is_maker: maker,
                    exchange_ts_us: now,
                    recv_ts_us: now,
                }));
            }
        }
    }

    async fn post_order_tx(&self, body: &Value) -> Result<(u16, Value)> {
        let resp = self
            .http
            .post(format!("{BULK_MAINNET_REST}/api/v1/order"))
            .json(body)
            .send()
            .await?;
        let status = resp.status().as_u16();
        let txt = resp.text().await.unwrap_or_default();
        let val = serde_json::from_str::<Value>(&txt).unwrap_or_else(|_| json!({"raw": txt}));
        Ok((status, val))
    }

    async fn fetch_full_account_raw(&self) -> Result<Value> {
        let owner = self
            .owner
            .as_deref()
            .ok_or_else(|| anyhow!("bulk owner not configured"))?;
        let resp = self
            .http
            .post(format!("{BULK_MAINNET_REST}/api/v1/account"))
            .json(&json!({"type": "fullAccount", "user": owner}))
            .send()
            .await?;
        let st = resp.status().as_u16();
        if st == 429 {
            return Err(anyhow!("bulk /api/v1/account rate limited (429)"));
        }
        let txt = resp.text().await.unwrap_or_default();
        if st != 200 {
            return Err(anyhow!("bulk /api/v1/account HTTP {st}: {txt}"));
        }
        let val: Value = serde_json::from_str(&txt)?;
        let full = val
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|row| row.get("fullAccount"))
            .cloned()
            .or_else(|| val.get("fullAccount").cloned())
            .or_else(|| val.get("data").cloned())
            .ok_or_else(|| anyhow!("unexpected bulk fullAccount payload"))?;
        Ok(full)
    }
}

#[async_trait]
impl ExchangeAdapter for BulkAdapter {
    fn venue_id(&self) -> VenueId {
        VenueId::Bulk
    }

    fn supports_maker(&self) -> bool {
        true
    }

    fn is_ready_to_trade(&self) -> bool {
        self.signer.is_some() && self.ws_ready.load(Ordering::Relaxed)
    }

    async fn place_maker_alo(&self, req: MakerOrderReq) -> SubmitOutcome {
        let t0 = now_us();
        let Some(signer) = self.signer.as_ref() else {
            return SubmitOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                client_order_id: req.client_order_id,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                err: Some("bulk signer not configured".into()),
                rtt_us: 0,
            };
        };
        let (native, px, qty) = {
            let specs = self.specs.read();
            match specs.get(&(VenueId::Bulk, req.symbol.to_uppercase())) {
                Some(sp) => (
                    sp.venue_symbol.clone(),
                    sp.round_price(req.price, req.side == Side::Sell),
                    sp.floor_qty(req.qty),
                ),
                None => (self.native_sym(&req.symbol), req.price, req.qty),
            }
        };
        if qty <= 0.0 || px <= 0.0 {
            return SubmitOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                client_order_id: req.client_order_id,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                err: Some("invalid rounded qty/px".into()),
                rtt_us: now_us() - t0,
            };
        }
        let nonce = signer.next_nonce();
        let signed = match signer.sign_limit_order(
            &native,
            req.side == Side::Buy,
            px,
            qty,
            BulkTif::Alo,
            req.reduce_only,
            nonce,
        ) {
            Ok(s) => s,
            Err(e) => {
                return SubmitOutcome {
                    status: OrderStatus::Rejected,
                    order_id: None,
                    client_order_id: req.client_order_id,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: false,
                    err: Some(e.to_string()),
                    rtt_us: now_us() - t0,
                };
            }
        };
        let oid = signed.order_id.clone().unwrap_or_default();
        if !oid.is_empty() {
            self.owned_orders
                .lock()
                .insert(oid.clone(), (req.symbol.to_uppercase(), req.client_order_id.clone()));
        }
        let out = match self.post_order_tx(&signed.body).await {
            Ok((429, _)) => SubmitOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                client_order_id: req.client_order_id,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: true,
                err: Some("bulk_429".into()),
                rtt_us: now_us() - t0,
            },
            Ok((200, val)) => parse_bulk_maker_ack(&val, oid.clone(), req.client_order_id, now_us() - t0),
            Ok((code, val)) => SubmitOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                client_order_id: req.client_order_id,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                err: Some(format!("bulk HTTP {code}: {val}")),
                rtt_us: now_us() - t0,
            },
            Err(e) => SubmitOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                client_order_id: req.client_order_id,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                err: Some(e.to_string()),
                rtt_us: now_us() - t0,
            },
        };
        if out.status.is_terminal() && !oid.is_empty() {
            self.owned_orders.lock().remove(&oid);
        }
        out
    }

    async fn modify_maker(&self, req: ModifyOrderReq) -> SubmitOutcome {
        let _ = self
            .cancel_order(&req.symbol, &req.order_id, &req.old_client_order_id)
            .await;
        self.place_maker_alo(MakerOrderReq {
            symbol: req.symbol,
            side: req.side,
            price: req.new_price,
            qty: req.new_qty,
            reduce_only: req.reduce_only,
            client_order_id: req.new_client_order_id,
        })
        .await
    }

    async fn cancel_order(
        &self,
        symbol: &str,
        order_id: &str,
        _client_order_id: &str,
    ) -> Result<(), String> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| "bulk signer not configured".to_string())?;
        let native = self.native_sym(symbol);
        let nonce = signer.next_nonce();
        let signed = signer
            .sign_cancel(&native, order_id, nonce)
            .map_err(|e| e.to_string())?;
        let (status, val) = self
            .post_order_tx(&signed.body)
            .await
            .map_err(|e| e.to_string())?;
        self.owned_orders.lock().remove(order_id);
        if status != 200 {
            return Err(format!("bulk cancel HTTP {status}: {val}"));
        }
        Ok(())
    }

    /// Shared-account SAFE cancel_all: cancels ONLY orders placed by this `BulkAdapter` instance!
    async fn cancel_all(&self, symbol: Option<&str>) -> Result<(), String> {
        let targets: Vec<(String, String, String)> = {
            let owned = self.owned_orders.lock();
            owned
                .iter()
                .filter(|(_, (sym, _))| {
                    symbol
                        .map(|s| s.eq_ignore_ascii_case(sym))
                        .unwrap_or(true)
                })
                .map(|(oid, (sym, cloid))| (sym.clone(), oid.clone(), cloid.clone()))
                .collect()
        };
        for (sym, oid, cloid) in targets {
            let _ = self.cancel_order(&sym, &oid, &cloid).await;
        }
        Ok(())
    }

    async fn send_taker_ioc(&self, req: TakerOrderReq) -> TakerOutcome {
        let send_ts_us = now_us();
        let Some(signer) = self.signer.as_ref() else {
            return TakerOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                margin_rejected: false,
                unresolved: false,
                err: Some("bulk signer not configured".into()),
                send_ts_us,
                ack_ts_us: now_us(),
                fill_ts_us: 0,
            };
        };
        let (native, px, qty) = {
            let specs = self.specs.read();
            match specs.get(&(VenueId::Bulk, req.symbol.to_uppercase())) {
                Some(sp) => (
                    sp.venue_symbol.clone(),
                    sp.round_price(req.limit_px, req.side == Side::Buy),
                    sp.floor_qty(req.qty),
                ),
                None => (self.native_sym(&req.symbol), req.limit_px, req.qty),
            }
        };
        if qty <= 0.0 || px <= 0.0 {
            return TakerOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                margin_rejected: false,
                unresolved: false,
                err: Some("invalid rounded taker qty/px".into()),
                send_ts_us,
                ack_ts_us: now_us(),
                fill_ts_us: 0,
            };
        }
        let nonce = signer.next_nonce();
        let signed = match signer.sign_limit_order(
            &native,
            req.side == Side::Buy,
            px,
            qty,
            BulkTif::Ioc,
            req.reduce_only,
            nonce,
        ) {
            Ok(s) => s,
            Err(e) => {
                return TakerOutcome {
                    status: OrderStatus::Rejected,
                    order_id: None,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: false,
                    margin_rejected: false,
                    unresolved: false,
                    err: Some(e.to_string()),
                    send_ts_us,
                    ack_ts_us: now_us(),
                    fill_ts_us: 0,
                };
            }
        };
        let oid = signed.order_id.clone().unwrap_or_default();
        match self.post_order_tx(&signed.body).await {
            Ok((429, _)) => TakerOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: true,
                margin_rejected: false,
                unresolved: false,
                err: Some("bulk_429".into()),
                send_ts_us,
                ack_ts_us: now_us(),
                fill_ts_us: 0,
            },
            Ok((200, val)) => {
                let ack_ts_us = now_us();
                let m = parse_bulk_maker_ack(&val, oid, req.client_order_id, ack_ts_us - send_ts_us);
                let margin_rej = m
                    .err
                    .as_deref()
                    .map(|e| e.to_lowercase().contains("risk") || e.to_lowercase().contains("margin"))
                    .unwrap_or(false);
                let filled = m.filled_qty > 0.0;
                TakerOutcome {
                    status: if filled {
                        if m.filled_qty + 1e-9 >= qty {
                            OrderStatus::Filled
                        } else {
                            OrderStatus::PartiallyFilled
                        }
                    } else if m.status == OrderStatus::Rejected {
                        OrderStatus::Rejected
                    } else {
                        OrderStatus::Canceled
                    },
                    order_id: m.order_id,
                    filled_qty: m.filled_qty,
                    avg_px: m.avg_px,
                    rate_limited: m.rate_limited,
                    margin_rejected: margin_rej,
                    unresolved: false,
                    err: m.err,
                    send_ts_us,
                    ack_ts_us,
                    fill_ts_us: if filled { ack_ts_us } else { 0 },
                }
            }
            Ok((code, val)) => TakerOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                margin_rejected: false,
                unresolved: code >= 500,
                err: Some(format!("bulk HTTP {code}: {val}")),
                send_ts_us,
                ack_ts_us: now_us(),
                fill_ts_us: 0,
            },
            Err(e) => TakerOutcome {
                status: OrderStatus::Unknown,
                order_id: None,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                margin_rejected: false,
                unresolved: true,
                err: Some(e.to_string()),
                send_ts_us,
                ack_ts_us: now_us(),
                fill_ts_us: 0,
            },
        }
    }

    async fn fetch_account_snapshot(&self) -> Result<AccountSnapshot> {
        let full = self.fetch_full_account_raw().await?;
        let margin = full.get("margin").cloned().unwrap_or_else(|| json!({}));
        let wallet_balance = j_f64(margin.get("totalMargin"));
        let used = j_f64(margin.get("marginUsed"));

        let mut positions = Vec::new();
        if let Some(arr) = full.get("positions").and_then(|v| v.as_array()) {
            for row in arr {
                if row.get("iso").and_then(|v| v.as_bool()).unwrap_or(false) {
                    continue;
                }
                let Some(raw_sym) = row.get("symbol").and_then(|v| v.as_str()) else {
                    continue;
                };
                let qty = j_f64(row.get("size"));
                if qty.abs() < 1e-12 {
                    continue;
                }
                let entry = j_f64(
                    row.get("price")
                        .or_else(|| row.get("entryPrice"))
                        .or_else(|| row.get("avgEntryPrice")),
                );
                let upnl = j_f64(row.get("unrealizedPnl"));
                let liq = row
                    .get("liquidationPrice")
                    .map(|v| j_f64(Some(v)))
                    .filter(|&p| p > 0.0);
                positions.push(VenuePosition {
                    symbol: bulk_canonical_symbol(raw_sym),
                    size: qty,
                    entry_px: if entry > 0.0 { Some(entry) } else { None },
                    unrealized_pnl: Some(upnl),
                    liq_px: liq,
                });
            }
        }
        let upnl_total = margin
            .get("unrealizedPnl")
            .map(|v| j_f64(Some(v)))
            .unwrap_or_else(|| {
                positions
                    .iter()
                    .filter_map(|p| p.unrealized_pnl)
                    .sum()
            });
        let equity = (wallet_balance + upnl_total).max(0.0);
        // Bulk allows 10x-40x cross leverage so raw `marginUsed` is tiny (~6-10% of notional),
        // which hides pre-existing account leverage (e.g. legacy Grid positions) and can cause
        // newly opened Carry legs to immediately breach `min_liq_distance_pct = 45%`.
        // Enforce a 20% effective margin floor (5x cap, matching RiskManager across all venues)
        // on our dedicated Bulk-Arb wallet so Carry legs stay safely above liquidation guards.
        let total_notional = j_f64(margin.get("notional")).abs();
        let eff_used = used.max(total_notional * 0.20);
        let free = (equity - eff_used).max(0.0);
        Ok(AccountSnapshot {
            venue: Some(VenueId::Bulk),
            equity_usd: equity,
            free_collateral_usd: free,
            margin_used_usd: eff_used,
            positions,
            ts_us: now_us(),
        })
    }

    async fn audit_orphan_orders(&self, tracked_order_ids: &HashSet<String>) -> usize {
        // Only audit orders owned by perp-arb-rs so we NEVER touch perp-grid-rs / perp-vol-rs orders!
        let orphans: Vec<(String, String, String)> = {
            let owned = self.owned_orders.lock();
            owned
                .iter()
                .filter(|(oid, _)| !tracked_order_ids.contains(*oid))
                .map(|(oid, (sym, cloid))| (sym.clone(), oid.clone(), cloid.clone()))
                .collect()
        };
        let mut canceled = 0usize;
        for (sym, oid, cloid) in orphans {
            debug!("[bulk] cancelling arb orphan order {oid} on {sym}");
            if self.cancel_order(&sym, &oid, &cloid).await.is_ok() {
                canceled += 1;
            }
        }
        canceled
    }
}

fn parse_bulk_maker_ack(
    val: &Value,
    expected_oid: String,
    cloid: String,
    rtt_us: i64,
) -> SubmitOutcome {
    if val.get("status").and_then(|v| v.as_str()) != Some("ok") {
        return SubmitOutcome {
            status: OrderStatus::Rejected,
            order_id: None,
            client_order_id: cloid,
            filled_qty: 0.0,
            avg_px: None,
            rate_limited: false,
            err: Some(format!("bulk error ack: {val}")),
            rtt_us,
        };
    }
    let Some(statuses) = val
        .get("response")
        .and_then(|r| r.get("data"))
        .and_then(|d| d.get("statuses"))
        .and_then(|s| s.as_array())
    else {
        return SubmitOutcome {
            status: OrderStatus::Open,
            order_id: Some(expected_oid),
            client_order_id: cloid,
            filled_qty: 0.0,
            avg_px: None,
            rate_limited: false,
            err: None,
            rtt_us,
        };
    };
    for st in statuses {
        let Some(obj) = st.as_object() else {
            continue;
        };
        for (tag, body) in obj {
            let oid = body
                .get("oid")
                .and_then(|v| v.as_str())
                .unwrap_or(&expected_oid)
                .to_string();
            if oid != expected_oid && statuses.len() > 1 {
                continue;
            }
            match tag.as_str() {
                "rejectedCrossing" => {
                    return SubmitOutcome {
                        status: OrderStatus::WouldCross,
                        order_id: None,
                        client_order_id: cloid,
                        filled_qty: 0.0,
                        avg_px: None,
                        rate_limited: false,
                        err: Some("would_cross".into()),
                        rtt_us,
                    };
                }
                "rejectedRiskLimit" | "rejectedInvalid" | "rejectedDuplicate" | "error" => {
                    return SubmitOutcome {
                        status: OrderStatus::Rejected,
                        order_id: None,
                        client_order_id: cloid,
                        filled_qty: 0.0,
                        avg_px: None,
                        rate_limited: false,
                        err: Some(format!("bulk {tag}: {body}")),
                        rtt_us,
                    };
                }
                "filled" | "partiallyFilled" => {
                    let filled_qty =
                        j_f64(body.get("filledSz").or_else(|| body.get("totalSz"))).abs();
                    let px = j_f64(body.get("avgPx").or_else(|| body.get("vwap")));
                    return SubmitOutcome {
                        status: if tag == "filled" {
                            OrderStatus::Filled
                        } else {
                            OrderStatus::PartiallyFilled
                        },
                        order_id: Some(oid),
                        client_order_id: cloid,
                        filled_qty,
                        avg_px: if px > 0.0 { Some(px) } else { None },
                        rate_limited: false,
                        err: None,
                        rtt_us,
                    };
                }
                _ => {
                    return SubmitOutcome {
                        status: OrderStatus::Open,
                        order_id: Some(oid),
                        client_order_id: cloid,
                        filled_qty: 0.0,
                        avg_px: None,
                        rate_limited: false,
                        err: None,
                        rtt_us,
                    };
                }
            }
        }
    }
    SubmitOutcome {
        status: OrderStatus::Open,
        order_id: Some(expected_oid),
        client_order_id: cloid,
        filled_qty: 0.0,
        avg_px: None,
        rate_limited: false,
        err: None,
        rtt_us,
    }
}

fn j_f64(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::RwLock;

    #[test]
    fn test_bulk_public_trade_frame_parsing() {
        let books = Arc::new(RwLock::new(HashMap::new()));
        let specs = Arc::new(RwLock::new(HashMap::new()));
        let (mtx, mut mrx) = mpsc::unbounded_channel();
        let (ptx, _prx) = mpsc::unbounded_channel();
        let adp = BulkAdapter::new(None, None, books, specs, mtx, ptx)
            .unwrap()
            .with_public_trades(true);
        let frame = json!({
            "type": "trades",
            "topic": "trades.BTC-USD",
            "data": {
                "trades": [{
                    "s": "BTC-USD",
                    "px": 49262.89,
                    "sz": 0.0449,
                    "time": 1798354689304i64,
                    "side": true
                }]
            }
        });
        adp.handle_ws_frame(&frame);
        match mrx.try_recv().expect("expected Bulk MarketEvent::Trade") {
            MarketEvent::Trade { venue, symbol, side, price, qty, ts_ms, .. } => {
                assert_eq!(venue, VenueId::Bulk);
                assert_eq!(symbol, "BTC");
                assert_eq!(side, Side::Buy);
                assert!((price - 49262.89).abs() < 1e-9);
                assert!((qty - 0.0449).abs() < 1e-9);
                assert_eq!(ts_ms, 1798354689304);
            }
            other => panic!("unexpected event {:?}", other),
        }
    }
}
