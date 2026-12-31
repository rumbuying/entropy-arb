pub mod signer;

use crate::traits::{
    FillDeduper, PacerStats, PlaceLimitReq, SharedBbos, SharedSpecs, SlidingPacer, SubmitOutcome,
    VenueEvent, VolVenue,
};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use reqwest::Client;
use serde_json::{json, Value};
use signer::{BulkSigner, BulkTif};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};
use vol_core::{
    canonical_symbol, now_ms, AccountSnapshot, ExchangeOrder, FillEvent, InstrumentSpec, MarketBbo,
    OrderPolicy, PositionSnapshot, Side, VenueId,
};

pub const BULK_MAINNET_REST: &str = "https://mainnet-api1.bulk.trade";
pub const BULK_MAINNET_WS: &str = "wss://mainnet-ws1.bulk.trade";
pub const BULK_TESTNET_REST: &str = "https://exchange-api.bulk.trade";
pub const BULK_TESTNET_WS: &str = "wss://exchange-ws1.bulk.trade";

pub struct BulkVenue {
    http: Client,
    rest_url: String,
    ws_url: String,
    owner: Option<String>,
    signer: Option<Arc<BulkSigner>>,
    specs: SharedSpecs,
    bbos: SharedBbos,
    read_pacer: SlidingPacer,
    write_pacer: SlidingPacer,
    stream_ok: Arc<AtomicBool>,
    deduper: Arc<Mutex<FillDeduper>>,
}

impl BulkVenue {
    pub fn new(
        is_mainnet: bool,
        owner: Option<String>,
        secret_b58: Option<&str>,
        max_writes_per_10s: usize,
        specs: SharedSpecs,
        bbos: SharedBbos,
    ) -> Result<Self> {
        let signer = match secret_b58 {
            Some(s) if !s.trim().is_empty() => {
                Some(Arc::new(BulkSigner::from_base58(s, is_mainnet)?))
            }
            _ => None,
        };
        let resolved_owner = owner
            .filter(|s| !s.trim().is_empty())
            .or_else(|| signer.as_ref().map(|s| s.pubkey_b58.clone()));

        let http = Client::builder()
            .pool_idle_timeout(Duration::from_secs(60))
            .tcp_keepalive(Duration::from_secs(20))
            .timeout(Duration::from_secs(12))
            .user_agent("perp-vol-rs/0.1")
            .build()?;

        let write_cap = max_writes_per_10s.clamp(1, 20);
        let spacing_ms = if write_cap > 8 {
            200
        } else {
            (10_000 / write_cap as u64).clamp(350, 1000)
        };

        Ok(Self {
            http,
            rest_url: if is_mainnet {
                BULK_MAINNET_REST.into()
            } else {
                BULK_TESTNET_REST.into()
            },
            ws_url: if is_mainnet {
                BULK_MAINNET_WS.into()
            } else {
                BULK_TESTNET_WS.into()
            },
            owner: resolved_owner,
            signer,
            specs,
            bbos,
            read_pacer: SlidingPacer::new(4, Duration::from_secs(10), Duration::from_millis(1200)),
            write_pacer: SlidingPacer::new(
                write_cap,
                Duration::from_secs(10),
                Duration::from_millis(spacing_ms),
            ),
            stream_ok: Arc::new(AtomicBool::new(false)),
            deduper: Arc::new(Mutex::new(FillDeduper::new(4096))),
        })
    }

    async fn post_account(&self, body: Value) -> Result<Value> {
        self.read_pacer.acquire().await;
        let resp = self
            .http
            .post(format!("{}/api/v1/account", self.rest_url))
            .json(&body)
            .send()
            .await?;
        if resp.status().as_u16() == 429 {
            self.read_pacer.note_cooldown(Duration::from_secs(20));
            return Err(anyhow!("bulk /api/v1/account rate limited (429)"));
        }
        if !resp.status().is_success() {
            let st = resp.status();
            let txt = resp.text().await.unwrap_or_default();
            return Err(anyhow!("bulk /api/v1/account HTTP {st}: {txt}"));
        }
        Ok(resp.json().await?)
    }

    async fn post_order_tx(&self, body: &Value) -> Result<(u16, Value)> {
        self.write_pacer.acquire().await;
        let resp = self
            .http
            .post(format!("{}/api/v1/order", self.rest_url))
            .json(body)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status == 429 {
            self.write_pacer.note_cooldown(Duration::from_secs(20));
            return Ok((429, json!({"error": "rate_limited"})));
        }
        let val: Value = resp.json().await.unwrap_or_else(|_| json!({}));
        Ok((status, val))
    }

    async fn fetch_full_account_raw(&self) -> Result<Value> {
        let owner = self
            .owner
            .as_deref()
            .ok_or_else(|| anyhow!("Bulk owner pubkey not configured"))?;
        let data = self
            .post_account(json!({ "type": "fullAccount", "user": owner }))
            .await?;
        let full = data
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|row| row.get("fullAccount"))
            .cloned()
            .ok_or_else(|| anyhow!("unexpected bulk fullAccount payload"))?;
        Ok(full)
    }

    fn native_sym(&self, canonical: &str) -> String {
        let c = canonical_symbol(canonical);
        self.specs
            .read()
            .get(&(VenueId::Bulk, c.clone()))
            .map(|s| s.venue_symbol.clone())
            .unwrap_or_else(|| VenueId::Bulk.native_symbol(&c))
    }
}

fn j_f64(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn parse_bulk_open_orders(full: &Value) -> Vec<ExchangeOrder> {
    let mut out = Vec::new();
    let Some(arr) = full.get("openOrders").and_then(|v| v.as_array()) else {
        return out;
    };
    let ts = now_ms();
    for row in arr {
        if row.get("iso").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        let raw_sym = row
            .get("symbol")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let oid = row
            .get("orderId")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if raw_sym.is_empty() || oid.is_empty() {
            continue;
        }
        let sym = canonical_symbol(raw_sym);
        let orig_sz = j_f64(row.get("originalSize").or_else(|| row.get("size")));
        let filled = j_f64(row.get("filledSize").or_else(|| row.get("executedSize"))).abs();
        let side = if let Some(s) = row.get("side").and_then(|v| v.as_str()) {
            if s.eq_ignore_ascii_case("buy") || s.eq_ignore_ascii_case("b") {
                Side::Buy
            } else {
                Side::Sell
            }
        } else if orig_sz >= 0.0 {
            Side::Buy
        } else {
            Side::Sell
        };
        let px = j_f64(row.get("price"));
        let reduce_only = row
            .get("reduceOnly")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        out.push(ExchangeOrder {
            venue: VenueId::Bulk,
            symbol: sym,
            order_id: oid,
            client_order_id: None,
            side,
            price: px,
            qty: orig_sz.abs(),
            filled_qty: filled,
            reduce_only,
            status: row
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("open")
                .to_string(),
            ts_ms: ts,
        });
    }
    out
}

#[async_trait]
impl VolVenue for BulkVenue {
    fn venue_id(&self) -> VenueId {
        VenueId::Bulk
    }

    fn has_credentials(&self) -> bool {
        self.signer.is_some()
    }

    fn is_stream_healthy(&self) -> bool {
        self.stream_ok.load(Ordering::Relaxed)
    }

    fn pacer_stats(&self) -> PacerStats {
        self.write_pacer.stats()
    }

    async fn load_markets(&self) -> Result<Vec<InstrumentSpec>> {
        self.read_pacer.acquire().await;
        let rows: Value = self
            .http
            .get(format!("{}/api/v1/exchangeInfo", self.rest_url))
            .send()
            .await?
            .json()
            .await?;
        let arr = rows
            .as_array()
            .ok_or_else(|| anyhow!("bulk exchangeInfo not array"))?;
        let mut specs_out = Vec::new();
        let mut guard = self.specs.write();
        for (idx, row) in arr.iter().enumerate() {
            if row.get("status").and_then(|v| v.as_str()) != Some("TRADING") {
                continue;
            }
            let Some(native) = row.get("symbol").and_then(|v| v.as_str()) else {
                continue;
            };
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
            let canon = canonical_symbol(native);
            let spec = InstrumentSpec {
                venue: VenueId::Bulk,
                symbol: canon.clone(),
                venue_symbol: native.to_string(),
                market_id: idx as i64,
                tick_size: tick,
                qty_step: step,
                price_decimals: pd,
                size_decimals: sd,
                min_qty: step,
                min_notional,
                max_leverage: max_lev,
                maker_fee_bps: 0.0,
                taker_fee_bps: 3.5,
            };
            guard.insert((VenueId::Bulk, canon), spec.clone());
            specs_out.push(spec);
        }
        Ok(specs_out)
    }

    async fn fetch_bbo(&self, sym: &str) -> Result<MarketBbo> {
        let canon = canonical_symbol(sym);
        if let Some(cached) = self.bbos.read().get(&(VenueId::Bulk, canon.clone())) {
            if now_ms() - cached.ts_ms < 2_500 && cached.is_valid() {
                return Ok(*cached);
            }
        }
        let native = self.native_sym(&canon);
        self.read_pacer.acquire().await;
        let ticker: Value = self
            .http
            .get(format!("{}/api/v1/ticker/{native}", self.rest_url))
            .send()
            .await?
            .json()
            .await?;
        let mark = j_f64(ticker.get("markPrice").or_else(|| ticker.get("lastPrice")));
        let bid = j_f64(ticker.get("bestBid").or_else(|| ticker.get("bid")));
        let ask = j_f64(ticker.get("bestAsk").or_else(|| ticker.get("ask")));
        let funding = j_f64(ticker.get("fundingRate"));
        let bbo = MarketBbo {
            bid: if bid > 0.0 { bid } else { mark },
            ask: if ask > 0.0 { ask } else { mark },
            bid_size: j_f64(ticker.get("bestBidSize")),
            ask_size: j_f64(ticker.get("bestAskSize")),
            mark: if mark > 0.0 { mark } else { 0.5 * (bid + ask) },
            funding_rate_hourly: funding,
            ts_ms: now_ms(),
        };
        if bbo.is_valid() {
            self.bbos.write().insert((VenueId::Bulk, canon), bbo);
        }
        Ok(bbo)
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
                let mark = j_f64(
                    row.get("fairPrice")
                        .or_else(|| row.get("markPrice")),
                );
                let upnl = j_f64(row.get("unrealizedPnl"));
                let liq = row
                    .get("liquidationPrice")
                    .map(|v| j_f64(Some(v)))
                    .filter(|&p| p > 0.0);
                let lev = j_f64(row.get("leverage")).max(1.0);
                positions.push(PositionSnapshot {
                    venue: VenueId::Bulk,
                    symbol: canonical_symbol(raw_sym),
                    qty,
                    entry_price: entry,
                    mark_price: mark,
                    unrealized_pnl: upnl,
                    liq_price: liq,
                    leverage: lev,
                });
            }
        }
        // Bulk `totalMargin` is wallet cash balance excluding unrealized PnL;
        // true mark-to-market equity MUST include `unrealizedPnl`.
        let upnl_total = margin
            .get("unrealizedPnl")
            .map(|v| j_f64(Some(v)))
            .unwrap_or_else(|| positions.iter().map(|p| p.unrealized_pnl).sum());
        let equity = (wallet_balance + upnl_total).max(0.0);
        let free = (equity - used).max(0.0);
        Ok(AccountSnapshot {
            venue: VenueId::Bulk,
            equity_usd: equity,
            free_margin_usd: free,
            margin_used_usd: used,
            positions,
            ts_ms: now_ms(),
        })
    }

    async fn fetch_open_orders(&self, sym_filter: Option<&str>) -> Result<Vec<ExchangeOrder>> {
        let full = self.fetch_full_account_raw().await?;
        let mut orders = parse_bulk_open_orders(&full);
        if let Some(s) = sym_filter {
            let target = canonical_symbol(s);
            orders.retain(|o| o.symbol == target);
        }
        Ok(orders)
    }

    async fn place_limit(&self, req: PlaceLimitReq) -> SubmitOutcome {
        let Some(signer) = self.signer.as_ref() else {
            return SubmitOutcome::err(req.client_order_id, "bulk signer not configured");
        };
        let native = self.native_sym(&req.symbol);
        let tif = match req.policy {
            OrderPolicy::PostOnly => BulkTif::Alo,
            OrderPolicy::Gtc => BulkTif::Gtc,
            OrderPolicy::Ioc => BulkTif::Ioc,
        };
        let nonce = signer.next_nonce();
        let signed = match signer.sign_limit_order(
            &native,
            req.side == Side::Buy,
            req.price,
            req.qty,
            tif,
            req.reduce_only,
            nonce,
        ) {
            Ok(s) => s,
            Err(e) => return SubmitOutcome::err(req.client_order_id, e.to_string()),
        };
        let oid = signed.order_id.clone().unwrap_or_default();
        match self.post_order_tx(&signed.body).await {
            Ok((429, _)) => SubmitOutcome::rate_limit(req.client_order_id, "bulk_429"),
            Ok((200, val)) => parse_bulk_submit_ack(&val, oid, req.client_order_id),
            Ok((code, val)) => {
                SubmitOutcome::err(req.client_order_id, format!("bulk HTTP {code}: {val}"))
            }
            Err(e) => SubmitOutcome::err(req.client_order_id, e.to_string()),
        }
    }

    async fn cancel_order(
        &self,
        sym: &str,
        order_id: &str,
        _client_order_id: Option<&str>,
    ) -> Result<()> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("bulk signer not configured"))?;
        let native = self.native_sym(sym);
        let nonce = signer.next_nonce();
        let signed = signer.sign_cancel(&native, order_id, nonce)?;
        let (status, val) = self.post_order_tx(&signed.body).await?;
        if status != 200 {
            return Err(anyhow!("bulk cancel HTTP {status}: {val}"));
        }
        Ok(())
    }

    async fn start_streams(
        self: Arc<Self>,
        canonical_symbols: Vec<String>,
        tx: mpsc::Sender<VenueEvent>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let mut backoff = Duration::from_secs(1);
        loop {
            if *shutdown.borrow() {
                break;
            }
            match tokio_tungstenite::connect_async(&self.ws_url).await {
                Ok((ws, _)) => {
                    backoff = Duration::from_secs(1);
                    let (mut write, mut read) = ws.split();
                    let mut subs = Vec::new();
                    if let Some(owner) = self.owner.as_deref() {
                        subs.push(json!({"type": "account", "user": owner}));
                    }
                    for sym in &canonical_symbols {
                        let native = self.native_sym(sym);
                        subs.push(json!({"type": "l2Snapshot", "symbol": native, "nlevels": 5}));
                        subs.push(json!({"type": "ticker", "symbol": native}));
                    }
                    if !subs.is_empty() {
                        let sub_msg = json!({"method": "subscribe", "subscription": subs});
                        if let Err(e) = write.send(Message::Text(sub_msg.to_string().into())).await {
                            warn!("[bulk] WS subscribe failed: {e}");
                            continue;
                        }
                    }
                    self.stream_ok.store(true, Ordering::Relaxed);
                    let _ = tx.send(VenueEvent::StreamUp(VenueId::Bulk)).await;
                    info!("[bulk] WS connected ({} topics)", subs.len());

                    let mut ping = tokio::time::interval(Duration::from_secs(20));
                    ping.tick().await;
                    loop {
                        tokio::select! {
                            _ = shutdown.changed() => {
                                if *shutdown.borrow() {
                                    self.stream_ok.store(false, Ordering::Relaxed);
                                    return;
                                }
                            }
                            _ = ping.tick() => {
                                if write.send(Message::Ping(vec![].into())).await.is_err() {
                                    break;
                                }
                            }
                            msg = read.next() => {
                                match msg {
                                    Some(Ok(Message::Text(txt))) => {
                                        if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                                            self.handle_ws_frame(&val, &tx).await;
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
                    self.stream_ok.store(false, Ordering::Relaxed);
                    let _ = tx
                        .send(VenueEvent::StreamDown {
                            venue: VenueId::Bulk,
                            reason: "ws_disconnected".into(),
                        })
                        .await;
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
    }
}

impl BulkVenue {
    async fn handle_ws_frame(&self, val: &Value, tx: &mpsc::Sender<VenueEvent>) {
        let data = val.get("data").unwrap_or(val);
        // 1. Live L2 BBO snapshot: {"type":"l2Snapshot","data":{"book":{"symbol":"ETH-USD","levels":[[bids],[asks]]}}}
        if let Some(book) = data.get("book") {
            if let Some(raw_sym) = book.get("symbol").and_then(|v| v.as_str()) {
                let levels = book.get("levels").and_then(|v| v.as_array());
                let bid_lvl = levels.and_then(|l| l.first()).and_then(|b| b.as_array()).and_then(|a| a.first());
                let ask_lvl = levels.and_then(|l| l.get(1)).and_then(|b| b.as_array()).and_then(|a| a.first());
                let bid = bid_lvl.map(|l| j_f64(l.get("px"))).unwrap_or(0.0);
                let bid_sz = bid_lvl.map(|l| j_f64(l.get("sz"))).unwrap_or(0.0);
                let ask = ask_lvl.map(|l| j_f64(l.get("px"))).unwrap_or(0.0);
                let ask_sz = ask_lvl.map(|l| j_f64(l.get("sz"))).unwrap_or(0.0);
                if bid > 0.0 && ask >= bid {
                    let canon = canonical_symbol(raw_sym);
                    let prev = self.bbos.read().get(&(VenueId::Bulk, canon.clone())).copied();
                    let bbo = MarketBbo {
                        bid,
                        ask,
                        bid_size: bid_sz,
                        ask_size: ask_sz,
                        mark: prev.map(|p| p.mark).filter(|&m| m > 0.0).unwrap_or(0.5 * (bid + ask)),
                        funding_rate_hourly: prev.map(|p| p.funding_rate_hourly).unwrap_or(0.0),
                        ts_ms: now_ms(),
                    };
                    self.bbos.write().insert((VenueId::Bulk, canon.clone()), bbo);
                    let _ = tx.try_send(VenueEvent::BboUpdated {
                        venue: VenueId::Bulk,
                        symbol: canon,
                        bbo,
                    });
                }
            }
        }

        // 2. Ticker updates: enrich markPrice + fundingRate (preserve live L2 bid/ask if already populated!)
        if let Some(t) = data.get("ticker").or_else(|| {
            if val.get("type").and_then(|v| v.as_str()) == Some("ticker") {
                Some(data)
            } else {
                None
            }
        }) {
            if let Some(raw_sym) = t.get("symbol").and_then(|v| v.as_str()) {
                let canon = canonical_symbol(raw_sym);
                let mark = j_f64(t.get("markPrice").or_else(|| t.get("lastPrice")));
                let t_bid = j_f64(t.get("bestBid").or_else(|| t.get("bid")));
                let t_ask = j_f64(t.get("bestAsk").or_else(|| t.get("ask")));
                let funding = j_f64(t.get("fundingRate"));
                let prev = self.bbos.read().get(&(VenueId::Bulk, canon.clone())).copied();
                let (bid, ask, bid_sz, ask_sz) = if t_bid > 0.0 && t_ask >= t_bid {
                    (t_bid, t_ask, j_f64(t.get("bestBidSize")), j_f64(t.get("bestAskSize")))
                } else if let Some(p) = prev.filter(|p| p.bid > 0.0 && p.ask > p.bid) {
                    (p.bid, p.ask, p.bid_size, p.ask_size)
                } else {
                    (mark, mark, 0.0, 0.0)
                };
                let bbo = MarketBbo {
                    bid,
                    ask,
                    bid_size: bid_sz,
                    ask_size: ask_sz,
                    mark: if mark > 0.0 { mark } else { 0.5 * (bid + ask) },
                    funding_rate_hourly: if funding.abs() > 0.0 {
                        funding
                    } else {
                        prev.map(|p| p.funding_rate_hourly).unwrap_or(0.0)
                    },
                    ts_ms: now_ms(),
                };
                if bbo.is_valid() {
                    self.bbos
                        .write()
                        .insert((VenueId::Bulk, canon.clone()), bbo);
                    let _ = tx.try_send(VenueEvent::BboUpdated {
                        venue: VenueId::Bulk,
                        symbol: canon,
                        bbo,
                    });
                }
            }
        }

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
                let _ = tx
                    .send(VenueEvent::Fill(FillEvent {
                        venue: VenueId::Bulk,
                        symbol: canonical_symbol(raw_sym),
                        trade_id: tid,
                        order_id: oid,
                        client_order_id: None,
                        side: if is_buy { Side::Buy } else { Side::Sell },
                        price: px,
                        qty,
                        fee_usd: fee,
                        is_maker: maker,
                        ts_ms: now_ms(),
                    }))
                    .await;
            }
        }
    }
}

fn parse_bulk_submit_ack(val: &Value, expected_oid: String, cloid: String) -> SubmitOutcome {
    if val.get("status").and_then(|v| v.as_str()) != Some("ok") {
        return SubmitOutcome::err(cloid, format!("bulk error ack: {val}"));
    }
    let Some(statuses) = val
        .get("response")
        .and_then(|r| r.get("data"))
        .and_then(|d| d.get("statuses"))
        .and_then(|s| s.as_array())
    else {
        return SubmitOutcome::ok(expected_oid, cloid);
    };
    for st in statuses {
        let Some(obj) = st.as_object() else {
            continue;
        };
        for (tag, body) in obj {
            let oid = body
                .get("oid")
                .and_then(|v| v.as_str())
                .unwrap_or(&expected_oid);
            if oid != expected_oid && statuses.len() > 1 {
                continue;
            }
            match tag.as_str() {
                "rejectedCrossing" => return SubmitOutcome::post_only_cross(cloid),
                "rejectedRiskLimit" | "rejectedInvalid" | "rejectedDuplicate" | "error" => {
                    return SubmitOutcome::err(cloid, format!("bulk {tag}: {body}"));
                }
                "filled" | "partiallyFilled" => {
                    let mut out = SubmitOutcome::ok(oid.to_string(), cloid);
                    out.filled_qty =
                        j_f64(body.get("filledSz").or_else(|| body.get("totalSz"))).abs();
                    let px = j_f64(body.get("avgPx").or_else(|| body.get("vwap")));
                    if px > 0.0 {
                        out.avg_px = Some(px);
                    }
                    return out;
                }
                _ => return SubmitOutcome::ok(oid.to_string(), cloid),
            }
        }
    }
    SubmitOutcome::ok(expected_oid, cloid)
}
