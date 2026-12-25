//! Ondo Perps adapter (`https://api.ondoperps.xyz`, `wss://api.ondoperps.xyz/ws`).
//!
//! Adapted from the battle-tested Ondo implementation in `perp-grid-rs` with full
//! `ExchangeAdapter` support for Mode A Funding Carry:
//! - Pure-Rust HMAC-SHA256 authentication (`ONDO-KEY-ID`, `ONDO-TIMESTAMP`, `ONDO-SIGN`).
//! - Public market discovery (`GET /v1/markets`), depth snapshots (`GET /v1/perps/depth`),
//!   and 1-hour live funding rates (`GET /v1/perps/funding_rates?market=<MKT>`).
//! - Live WS L2 snapshots (`depthBooksPerps`) + authenticated private fills (`fillsPerps`)
//!   & order status updates (`ordersPerps`).
//! - Maker PostOnly ALO (`postOnly: true, timeInForce: "GTC"`), Modify (cancel+replace),
//!   Cancel, Taker IOC (`timeInForce: "IOC"`), and `owned_orders`-safe `cancel_all` / `audit_orphan_orders`.

use crate::codec::hmac_sha256;
use crate::traits::*;
use anyhow::{anyhow, Result};
use arb_core::{
    now_us, AccountSnapshot, FillEvent, InstrumentSpec, OrderBook, OrderStatus, OrderUpdateEvent,
    Side, VenueId, VenuePosition,
};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

pub const ONDO_REST_URL: &str = "https://api.ondoperps.xyz";
pub const ONDO_WS_URL: &str = "wss://api.ondoperps.xyz/ws";

/// Normalize Ondo Perps native market ticker to canonical Carry symbol.
///
/// Examples:
/// - `BTC-USD.P` -> `BTC`
/// - `kPEPE-USD.P` -> `KPEPE`
/// - `NVDA-USD.P` -> `NVDA`
/// - `SPCX-USD.P` -> `SPCX`
pub fn ondo_canonical_symbol(raw: &str) -> String {
    let mut s = raw.trim().to_uppercase();
    for suf in ["-USD.P", "-USDC.P", "-USDT.P", "-PERP", "-USD", "-USDC", "-USDT"] {
        if let Some(stripped) = s.strip_suffix(suf) {
            s = stripped.to_string();
            break;
        }
    }
    match s.as_str() {
        "1000PEPE" => "KPEPE".into(),
        "1000BONK" => "KBONK".into(),
        "1000SHIB" => "KSHIB".into(),
        "1000FLOKI" => "KFLOKI".into(),
        _ => s,
    }
}

#[derive(Debug, Clone)]
pub struct OndoSigner {
    pub api_key: String,
    api_secret: String,
}

impl OndoSigner {
    pub fn new(api_key: &str, api_secret: &str) -> Result<Self> {
        let k = api_key.trim().to_string();
        let s = api_secret.trim().to_string();
        if k.is_empty() || s.is_empty() {
            return Err(anyhow!("Ondo API key/secret cannot be empty"));
        }
        Ok(Self {
            api_key: k,
            api_secret: s,
        })
    }

    pub fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    pub fn sign_payload(&self, payload: &str) -> String {
        hex::encode(hmac_sha256(self.api_secret.as_bytes(), payload.as_bytes()))
    }

    /// Sign REST request: `{ts_ms}{METHOD}{path_and_query}{body}`.
    pub fn rest_headers(
        &self,
        method: &str,
        path_qs: &str,
        body: &str,
    ) -> [(String, String); 3] {
        let ts = Self::now_ms().to_string();
        let payload = format!("{ts}{}{path_qs}{body}", method.to_uppercase());
        let sig = self.sign_payload(&payload);
        [
            ("ONDO-KEY-ID".to_string(), self.api_key.clone()),
            ("ONDO-TIMESTAMP".to_string(), ts),
            ("ONDO-SIGN".to_string(), sig),
        ]
    }

    /// Sign WS login: `{ts_ms}ondo_perps_ws_login`.
    pub fn ws_login_args(&self) -> (u64, String) {
        let ts = Self::now_ms();
        let sig = self.sign_payload(&format!("{ts}ondo_perps_ws_login"));
        (ts, sig)
    }
}

#[derive(Debug, Clone)]
pub struct OndoMarketInfo {
    pub native_market: String,
    pub canonical_symbol: String,
    pub tick_size: f64,
    pub step_size: f64,
    pub min_base: f64,
    pub max_leverage: f64,
    pub maker_fee_bps: f64,
    pub taker_fee_bps: f64,
}

#[derive(Debug, Clone)]
pub struct OndoFundingSample {
    pub native_market: String,
    pub canonical_symbol: String,
    pub funding_rate_1h: f64,
    pub mark_price: f64,
}

/// Fetch all TRADING perpetual markets on Ondo Perps (`GET /v1/markets`).
pub async fn fetch_ondo_markets(http: &Client) -> Result<Vec<OndoMarketInfo>> {
    let val = http
        .get(format!("{ONDO_REST_URL}/v1/markets"))
        .send()
        .await?
        .json::<Value>()
        .await?;
    let pairs = val
        .get("result")
        .and_then(|r| r.get("perps"))
        .and_then(|p| p.get("tradingPairs"))
        .and_then(|t| t.as_array())
        .ok_or_else(|| anyhow!("ondo /v1/markets missing result.perps.tradingPairs"))?;
    let mut out = Vec::with_capacity(pairs.len());
    for p in pairs {
        let state = p.get("tradingState").and_then(|v| v.as_str()).unwrap_or("");
        if !state.eq_ignore_ascii_case("TRADING") {
            continue;
        }
        let Some(native) = p.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let tick = j_f64(p.get("quoteIncrement"));
        let step = j_f64(p.get("baseIncrement"));
        let tick = if tick > 0.0 { tick } else { 0.01 };
        let step = if step > 0.0 { step } else { 0.001 };
        let maker_bps = j_f64(p.get("makerFee")) * 1e4;
        let taker_bps = j_f64(p.get("takerFee")) * 1e4;
        let max_lev = p
            .get("marginInfo")
            .and_then(|m| m.as_array())
            .and_then(|arr| arr.first())
            .and_then(|m0| m0.get("maxLeverage"))
            .map(|v| j_f64(Some(v)))
            .filter(|&x| x >= 1.0 && x <= 100.0)
            .unwrap_or_else(|| {
                let d = j_f64(p.get("defaultLeverage"));
                if d >= 1.0 { d } else { 5.0 }
            });
        out.push(OndoMarketInfo {
            native_market: native.to_string(),
            canonical_symbol: ondo_canonical_symbol(native),
            tick_size: tick,
            step_size: step,
            min_base: step,
            max_leverage: max_lev,
            maker_fee_bps: if maker_bps.is_finite() && maker_bps >= 0.0 {
                maker_bps
            } else {
                2.0
            },
            taker_fee_bps: if taker_bps.is_finite() && taker_bps >= 0.0 {
                taker_bps
            } else {
                5.0
            },
        });
    }
    Ok(out)
}

/// Fetch live 1-hour funding rate & mark price for a single Ondo perp market
/// (`GET /v1/perps/funding_rates?market=<MKT>`).
pub async fn fetch_ondo_funding_rate(http: &Client, native_market: &str) -> Option<OndoFundingSample> {
    let url = format!("{ONDO_REST_URL}/v1/perps/funding_rates?market={native_market}");
    let val = http.get(&url).send().await.ok()?.json::<Value>().await.ok()?;
    if val.get("success").and_then(|v| v.as_bool()) == Some(false) {
        return None;
    }
    let res = val.get("result")?;
    let rate = j_f64(res.get("rate"));
    if !rate.is_finite() {
        return None;
    }
    let mut mark_px = 0.0f64;
    if let Some(prems) = res.get("premiums").and_then(|v| v.as_array()) {
        // Use latest premium observation (last or first with positive mark)
        for item in prems.iter().rev() {
            let m = j_f64(item.get("mark"));
            if m > 0.0 && m.is_finite() {
                mark_px = m;
                break;
            }
            let b = j_f64(item.get("bid"));
            let a = j_f64(item.get("ask"));
            if b > 0.0 && a > 0.0 {
                mark_px = 0.5 * (b + a);
                break;
            }
        }
    }
    Some(OndoFundingSample {
        native_market: native_market.to_string(),
        canonical_symbol: ondo_canonical_symbol(native_market),
        funding_rate_1h: rate,
        mark_price: mark_px,
    })
}

pub struct OndoAdapter {
    signer: Option<Arc<OndoSigner>>,
    http: Client,
    books: SharedBooks,
    specs: SharedSpecs,
    market_tx: mpsc::UnboundedSender<MarketEvent>,
    private_tx: mpsc::UnboundedSender<PrivateEvent>,
    deduper: Arc<Mutex<FillDeduper>>,
    /// Maps Ondo `order_id -> (canonical_symbol, client_order_id)` for orders owned by THIS engine.
    owned_orders: Arc<Mutex<HashMap<String, (String, String)>>>,
}

impl OndoAdapter {
    pub fn new(
        signer: Option<Arc<OndoSigner>>,
        books: SharedBooks,
        specs: SharedSpecs,
        market_tx: mpsc::UnboundedSender<MarketEvent>,
        private_tx: mpsc::UnboundedSender<PrivateEvent>,
    ) -> Result<Self> {
        let http = Client::builder()
            .pool_idle_timeout(Duration::from_secs(75))
            .timeout(Duration::from_secs(10))
            .user_agent("entropy-arb/1.0")
            .build()?;
        Ok(Self {
            signer,
            http,
            books,
            specs,
            market_tx,
            private_tx,
            deduper: Arc::new(Mutex::new(FillDeduper::new(4096))),
            owned_orders: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn has_signer(&self) -> bool {
        self.signer.is_some()
    }

    fn native_sym(&self, canonical: &str) -> String {
        let cu = canonical.to_uppercase();
        if let Some(sp) = self.specs.read().get(&(VenueId::Ondo, cu.clone())) {
            return sp.venue_symbol.clone();
        }
        format!("{cu}-USD.P")
    }

    async fn signed_request(
        &self,
        method: &str,
        path_qs: &str,
        body_opt: Option<&Value>,
    ) -> Result<(u16, Value)> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("ondo signer not configured"))?;
        let body_str = match body_opt {
            Some(v) => serde_json::to_string(v)?,
            None => String::new(),
        };
        let hdrs = signer.rest_headers(method, path_qs, &body_str);
        let url = format!("{ONDO_REST_URL}{path_qs}");
        let mut req = match method.to_uppercase().as_str() {
            "GET" => self.http.get(&url),
            "POST" => self
                .http
                .post(&url)
                .header("Content-Type", "application/json")
                .body(body_str),
            "DELETE" => self.http.delete(&url),
            other => return Err(anyhow!("unsupported HTTP method {other}")),
        };
        for (k, v) in hdrs {
            req = req.header(&k, &v);
        }
        let resp = req.send().await?;
        let code = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let val = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!({ "raw": text }));
        Ok((code, val))
    }

    pub async fn load_markets(&self, symbols: &[(String, Option<String>)]) -> Result<()> {
        let mkts = fetch_ondo_markets(&self.http).await?;
        let mut by_native: HashMap<String, &OndoMarketInfo> = HashMap::new();
        let mut by_canon: HashMap<String, &OndoMarketInfo> = HashMap::new();
        for m in &mkts {
            by_native.insert(m.native_market.to_uppercase(), m);
            by_canon.insert(m.canonical_symbol.clone(), m);
        }

        let mut loaded = 0usize;
        let mut seed_pairs: Vec<(String, String)> = Vec::new();
        for (canon, ov) in symbols {
            let cu = canon.to_uppercase();
            let info_opt = ov
                .as_deref()
                .and_then(|n| by_native.get(&n.to_uppercase()).copied())
                .or_else(|| by_canon.get(&cu).copied());
            let Some(m) = info_opt else {
                debug!("[ondo] market not listed for {cu}");
                continue;
            };
            let spec = InstrumentSpec {
                venue: VenueId::Ondo,
                symbol: cu.clone(),
                venue_symbol: m.native_market.clone(),
                market_id: loaded as i64,
                tick_size: m.tick_size,
                step_size: m.step_size,
                min_notional: 5.0,
                min_base: m.min_base,
                max_leverage: m.max_leverage,
                maker_fee_bps: m.maker_fee_bps,
                taker_fee_bps: m.taker_fee_bps,
                price_decimals: decimals_from_step(m.tick_size),
                size_decimals: decimals_from_step(m.step_size),
                use_hl_sigfig: false,
                tick_tiers: Vec::new(),
            };
            self.specs.write().insert((VenueId::Ondo, cu.clone()), spec);
            self.books
                .write()
                .entry((VenueId::Ondo, cu.clone()))
                .or_insert_with(OrderBook::new);
            seed_pairs.push((cu, m.native_market.clone()));
            loaded += 1;
        }

        seed_ondo_depths(&self.http, &self.books, &seed_pairs).await;

        info!("[ondo] loaded {} market specs", loaded);
        Ok(())
    }

    pub fn spawn_streams(&self, symbols: Vec<String>, mut shutdown: watch::Receiver<bool>) {
        let books = Arc::clone(&self.books);
        let specs = Arc::clone(&self.specs);
        let signer = self.signer.clone();
        let market_tx = self.market_tx.clone();
        let private_tx = self.private_tx.clone();
        let deduper = Arc::clone(&self.deduper);
        let owned_orders = Arc::clone(&self.owned_orders);

        tokio::spawn(async move {
            let mut backoff_ms = 1000u64;
            loop {
                if *shutdown.borrow() {
                    break;
                }
                let mut native_to_canon: HashMap<String, String> = HashMap::new();
                let mut natives: Vec<String> = Vec::new();
                {
                    let sp_r = specs.read();
                    for sym in &symbols {
                        let cu = sym.to_uppercase();
                        if let Some(sp) = sp_r.get(&(VenueId::Ondo, cu.clone())) {
                            native_to_canon.insert(sp.venue_symbol.clone(), cu);
                            natives.push(sp.venue_symbol.clone());
                        }
                    }
                }
                if natives.is_empty() {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }

                match connect_async(ONDO_WS_URL).await {
                    Ok((ws, _)) => {
                        backoff_ms = 1000;
                        info!(
                            "[ondo] WS connected ({} symbols, private={})",
                            natives.len(),
                            signer.is_some()
                        );
                        let (mut write, mut read) = ws.split();

                        // Subscribe public full-snapshot L2 depthBooksPerps
                        let mut sub_ok = true;
                        for mkt in &natives {
                            let sub = json!({
                                "op": "subscribe",
                                "channel": "depthBooksPerps",
                                "market": mkt,
                            });
                            if write.send(Message::Text(sub.to_string())).await.is_err() {
                                sub_ok = false;
                                break;
                            }
                        }

                        // Authenticate & subscribe private fillsPerps + ordersPerps
                        if sub_ok {
                            if let Some(ref sg) = signer {
                                let (ts, sig) = sg.ws_login_args();
                                let login = json!({
                                    "op": "login",
                                    "args": {
                                        "key": sg.api_key,
                                        "timestamp": ts,
                                        "sign": sig,
                                    }
                                });
                                if write.send(Message::Text(login.to_string())).await.is_err() {
                                    sub_ok = false;
                                } else {
                                    let sub_fills = json!({"op": "subscribe", "channel": "fillsPerps"});
                                    let sub_orders = json!({"op": "subscribe", "channel": "ordersPerps"});
                                    if write.send(Message::Text(sub_fills.to_string())).await.is_err()
                                        || write.send(Message::Text(sub_orders.to_string())).await.is_err()
                                    {
                                        sub_ok = false;
                                    } else {
                                        let _ = private_tx.send(PrivateEvent::StreamReady(VenueId::Ondo));
                                    }
                                }
                            }
                        }
                        if !sub_ok {
                            warn!("[ondo] WS subscribe failed, reconnecting");
                            let _ = market_tx.send(MarketEvent::StreamDown(VenueId::Ondo));
                            continue;
                        }
                        let _ = market_tx.send(MarketEvent::StreamUp(VenueId::Ondo));

                        let mut ping_iv = tokio::time::interval(Duration::from_secs(20));
                        ping_iv.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

                        loop {
                            tokio::select! {
                                _ = shutdown.changed() => {
                                    if *shutdown.borrow() {
                                        let _ = write.close().await;
                                        return;
                                    }
                                }
                                _ = ping_iv.tick() => {
                                    let ping = json!({"op": "ping"});
                                    if write.send(Message::Text(ping.to_string())).await.is_err() {
                                        break;
                                    }
                                }
                                next_msg = read.next() => {
                                    match next_msg {
                                        Some(Ok(Message::Text(txt))) => {
                                            if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                                                handle_ondo_ws_msg(
                                                    &val,
                                                    &native_to_canon,
                                                    &books,
                                                    &market_tx,
                                                    &private_tx,
                                                    &deduper,
                                                    &owned_orders,
                                                );
                                            }
                                        }
                                        Some(Ok(Message::Ping(p))) => {
                                            let _ = write.send(Message::Pong(p)).await;
                                        }
                                        Some(Ok(Message::Pong(_))) => {}
                                        Some(Ok(Message::Close(_))) | None => {
                                            warn!("[ondo] WS closed, reconnecting...");
                                            break;
                                        }
                                        Some(Err(e)) => {
                                            warn!("[ondo] WS read error: {e}");
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        let _ = market_tx.send(MarketEvent::StreamDown(VenueId::Ondo));
                        if signer.is_some() {
                            let _ = private_tx.send(PrivateEvent::StreamDown(VenueId::Ondo));
                        }
                    }
                    Err(e) => {
                        warn!("[ondo] WS connect failed: {e}");
                    }
                }
                tokio::select! {
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            break;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                }
                backoff_ms = (backoff_ms * 2).min(15_000);
            }
        });
    }
}

#[async_trait]
impl ExchangeAdapter for OndoAdapter {
    fn venue_id(&self) -> VenueId {
        VenueId::Ondo
    }

    fn supports_maker(&self) -> bool {
        self.signer.is_some()
    }

    fn is_ready_to_trade(&self) -> bool {
        self.signer.is_some()
    }

    async fn place_maker_alo(&self, req: MakerOrderReq) -> SubmitOutcome {
        let t0 = now_us();
        if self.signer.is_none() {
            return SubmitOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                client_order_id: req.client_order_id,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                err: Some("ondo signer not configured".into()),
                rtt_us: now_us() - t0,
            };
        }
        let canon = req.symbol.to_uppercase();
        let (native, px, qty, px_dec, sz_dec) = {
            let sp_r = self.specs.read();
            match sp_r.get(&(VenueId::Ondo, canon.clone())) {
                Some(sp) => (
                    sp.venue_symbol.clone(),
                    sp.round_price(req.price, req.side == Side::Sell),
                    sp.floor_qty(req.qty),
                    sp.price_decimals,
                    sp.size_decimals,
                ),
                None => (self.native_sym(&canon), req.price, req.qty, 4, 4),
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
        let body = json!({
            "side": if req.side == Side::Buy { "buy" } else { "sell" },
            "market": native,
            "size": fmt_dec(qty, sz_dec),
            "price": fmt_dec(px, px_dec),
            "type": "limit",
            "clientOrderId": req.client_order_id,
            "postOnly": true,
            "timeInForce": "GTC",
            "reduceOnly": req.reduce_only,
        });
        match self.signed_request("POST", "/v1/perps/orders", Some(&body)).await {
            Ok((429, _)) => SubmitOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                client_order_id: req.client_order_id,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: true,
                err: Some("ondo_429".into()),
                rtt_us: now_us() - t0,
            },
            Ok((200 | 201 | 202, val)) => {
                let out = parse_ondo_order_ack(&val, req.client_order_id.clone(), true, now_us() - t0);
                if matches!(out.status, OrderStatus::Open | OrderStatus::PartiallyFilled) {
                    if let Some(ref oid) = out.order_id {
                        self.owned_orders
                            .lock()
                            .insert(oid.clone(), (canon, req.client_order_id));
                    }
                }
                out
            }
            Ok((code, val)) => {
                let low = val.to_string().to_lowercase();
                let is_cross = low.contains("post") && (low.contains("cross") || low.contains("only") || low.contains("taker"));
                SubmitOutcome {
                    status: if is_cross {
                        OrderStatus::WouldCross
                    } else {
                        OrderStatus::Rejected
                    },
                    order_id: None,
                    client_order_id: req.client_order_id,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: code == 429,
                    err: Some(format!("ondo HTTP {code}: {val}")),
                    rtt_us: now_us() - t0,
                }
            }
            Err(e) => SubmitOutcome {
                status: OrderStatus::Unknown,
                order_id: None,
                client_order_id: req.client_order_id,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                err: Some(e.to_string()),
                rtt_us: now_us() - t0,
            },
        }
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
        _symbol: &str,
        order_id: &str,
        _client_order_id: &str,
    ) -> Result<(), String> {
        let path = format!("/v1/perps/orders/{order_id}");
        let res = self
            .signed_request("DELETE", &path, None)
            .await
            .map_err(|e| e.to_string())?;
        self.owned_orders.lock().remove(order_id);
        let (code, val) = res;
        if (200..300).contains(&code) || code == 404 {
            return Ok(());
        }
        let low = val.to_string().to_lowercase();
        if low.contains("not found") || low.contains("already") || low.contains("closed") {
            return Ok(());
        }
        Err(format!("ondo cancel HTTP {code}: {val}"))
    }

    /// Safe cancel_all: cancels ONLY orders placed by this `OndoAdapter` instance.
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
        if self.signer.is_none() {
            return TakerOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                margin_rejected: false,
                unresolved: false,
                err: Some("ondo signer not configured".into()),
                send_ts_us,
                ack_ts_us: now_us(),
                fill_ts_us: 0,
            };
        }
        let canon = req.symbol.to_uppercase();
        let (native, px, qty, px_dec, sz_dec) = {
            let sp_r = self.specs.read();
            match sp_r.get(&(VenueId::Ondo, canon.clone())) {
                Some(sp) => (
                    sp.venue_symbol.clone(),
                    sp.round_price(req.limit_px, req.side == Side::Buy),
                    sp.floor_qty(req.qty),
                    sp.price_decimals,
                    sp.size_decimals,
                ),
                None => (self.native_sym(&canon), req.limit_px, req.qty, 4, 4),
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
        let body = json!({
            "side": if req.side == Side::Buy { "buy" } else { "sell" },
            "market": native,
            "size": fmt_dec(qty, sz_dec),
            "price": fmt_dec(px, px_dec),
            "type": "limit",
            "clientOrderId": req.client_order_id,
            "postOnly": false,
            "timeInForce": "IOC",
            "reduceOnly": req.reduce_only,
        });
        match self.signed_request("POST", "/v1/perps/orders", Some(&body)).await {
            Ok((429, _)) => TakerOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: true,
                margin_rejected: false,
                unresolved: false,
                err: Some("ondo_429".into()),
                send_ts_us,
                ack_ts_us: now_us(),
                fill_ts_us: 0,
            },
            Ok((200 | 201 | 202, val)) => {
                let ack_ts_us = now_us();
                let m = parse_ondo_order_ack(&val, req.client_order_id, false, ack_ts_us - send_ts_us);
                let filled = m.filled_qty > 0.0;
                let low = m.err.as_deref().unwrap_or("").to_lowercase();
                let margin_rej = low.contains("margin") || low.contains("insufficient");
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
            Ok((code, val)) => {
                let low = val.to_string().to_lowercase();
                let margin_rej = low.contains("margin") || low.contains("insufficient");
                TakerOutcome {
                    status: OrderStatus::Rejected,
                    order_id: None,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: code == 429,
                    margin_rejected: margin_rej,
                    unresolved: code >= 500,
                    err: Some(format!("ondo HTTP {code}: {val}")),
                    send_ts_us,
                    ack_ts_us: now_us(),
                    fill_ts_us: 0,
                }
            }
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
        let (bal_res, pos_res) = tokio::join!(
            self.signed_request("GET", "/v1/perps/balance", None),
            self.signed_request("GET", "/v1/perps/positions", None)
        );
        let (b_code, b_val) = bal_res?;
        if !(200..300).contains(&b_code) || b_val.get("success").and_then(|v| v.as_bool()) == Some(false) {
            return Err(anyhow!("ondo balance HTTP {b_code}: {b_val}"));
        }
        let (p_code, p_val) = pos_res?;
        if !(200..300).contains(&p_code) || p_val.get("success").and_then(|v| v.as_bool()) == Some(false) {
            return Err(anyhow!("ondo positions HTTP {p_code}: {p_val}"));
        }

        let b_obj = b_val.get("result").unwrap_or(&b_val);
        let equity = j_f64(
            b_obj
                .get("marginBalance")
                .or_else(|| b_obj.get("equity"))
                .or_else(|| b_obj.get("totalBalance")),
        )
        .max(0.0);
        let raw_avail = j_f64(
            b_obj
                .get("availableMargin")
                .or_else(|| b_obj.get("freeCollateral")),
        )
        .max(0.0);
        let raw_used = (equity - raw_avail).max(0.0);

        let mut positions = Vec::new();
        let mut total_notional = 0.0f64;
        if let Some(arr) = p_val.get("result").and_then(|v| v.as_array()) {
            for row in arr {
                let Some(raw_sym) = row.get("market").and_then(|v| v.as_str()) else {
                    continue;
                };
                let raw_qty = j_f64(
                    row.get("netQuantity")
                        .or_else(|| row.get("size"))
                        .or_else(|| row.get("quantity")),
                );
                let dir = row.get("direction").and_then(|v| v.as_str()).unwrap_or("");
                let signed_qty = if dir.eq_ignore_ascii_case("short") && raw_qty > 0.0 {
                    -raw_qty
                } else if dir.eq_ignore_ascii_case("long") && raw_qty < 0.0 {
                    raw_qty.abs()
                } else {
                    raw_qty
                };
                if signed_qty.abs() < 1e-12 {
                    continue;
                }
                let entry = j_f64(row.get("averageEntryPrice").or_else(|| row.get("entryPrice")));
                let mark = j_f64(row.get("markPrice"));
                let upnl = j_f64(row.get("unrealizedPnl"));
                let liq = row
                    .get("liquidationPrice")
                    .map(|v| j_f64(Some(v)))
                    .filter(|&p| p > 0.0);
                let ref_px = if mark > 0.0 { mark } else { entry };
                total_notional += signed_qty.abs() * ref_px;
                positions.push(VenuePosition {
                    symbol: ondo_canonical_symbol(raw_sym),
                    size: signed_qty,
                    entry_px: if entry > 0.0 { Some(entry) } else { None },
                    unrealized_pnl: Some(upnl),
                    liq_px: liq,
                });
            }
        }
        let eff_used = raw_used.max(total_notional * 0.20);
        let free = (equity - eff_used).max(0.0);
        Ok(AccountSnapshot {
            venue: Some(VenueId::Ondo),
            equity_usd: equity,
            free_collateral_usd: free,
            margin_used_usd: eff_used,
            positions,
            ts_us: now_us(),
        })
    }

    async fn audit_orphan_orders(&self, tracked_order_ids: &HashSet<String>) -> usize {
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
            debug!("[ondo] cancelling arb orphan order {oid} on {sym}");
            if self.cancel_order(&sym, &oid, &cloid).await.is_ok() {
                canceled += 1;
            }
        }
        canceled
    }
}

async fn seed_ondo_depths(http: &Client, books: &SharedBooks, pairs: &[(String, String)]) {
    for chunk in pairs.chunks(8) {
        let futs: Vec<_> = chunk
            .iter()
            .map(|(canon, native)| async move {
                let url = format!("{ONDO_REST_URL}/v1/perps/depth?market={native}");
                let Ok(resp) = http.get(&url).send().await else {
                    return;
                };
                let Ok(val) = resp.json::<Value>().await else {
                    return;
                };
                let res = val.get("result").unwrap_or(&val);
                let bids = parse_levels(res.get("bids"));
                let asks = parse_levels(res.get("asks"));
                if !bids.is_empty() && !asks.is_empty() {
                    books
                        .write()
                        .entry((VenueId::Ondo, canon.clone()))
                        .or_insert_with(OrderBook::new)
                        .apply_snapshot(bids, asks, 1);
                }
            })
            .collect();
        let _ = futures_util::future::join_all(futs).await;
    }
}

fn handle_ondo_ws_msg(
    val: &Value,
    native_to_canon: &HashMap<String, String>,
    books: &SharedBooks,
    market_tx: &mpsc::UnboundedSender<MarketEvent>,
    private_tx: &mpsc::UnboundedSender<PrivateEvent>,
    deduper: &Arc<Mutex<FillDeduper>>,
    owned_orders: &Arc<Mutex<HashMap<String, (String, String)>>>,
) {
    let ch = val.get("channel").and_then(|v| v.as_str()).unwrap_or("");
    let typ = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
    if matches!(typ, "pong" | "subscribed" | "unsubscribed" | "info" | "login") {
        return;
    }
    let Some(data) = val.get("data") else {
        return;
    };

    if ch == "depthBooksPerps" {
        let native = val
            .get("market")
            .and_then(|v| v.as_str())
            .or_else(|| data.get("market").and_then(|v| v.as_str()))
            .unwrap_or("");
        if native.is_empty() {
            return;
        }
        let canon = native_to_canon
            .get(native)
            .cloned()
            .unwrap_or_else(|| ondo_canonical_symbol(native));
        let bids = parse_levels(data.get("bids"));
        let asks = parse_levels(data.get("asks"));
        if bids.is_empty() || asks.is_empty() {
            return;
        }
        let seq = data
            .get("time")
            .and_then(|v| v.as_u64())
            .unwrap_or(1);
        {
            let mut b_w = books.write();
            b_w.entry((VenueId::Ondo, canon.clone()))
                .or_insert_with(OrderBook::new)
                .apply_snapshot(bids, asks, seq);
        }
        let _ = market_tx.send(MarketEvent::BookUpdated {
            venue: VenueId::Ondo,
            symbol: canon,
            recv_ts_us: now_us(),
        });
        return;
    }

    if ch == "fillsPerps" {
        let items: Vec<&Value> = if let Some(arr) = data.as_array() {
            arr.iter().collect()
        } else {
            vec![data]
        };
        for f in items {
            let native = f.get("market").and_then(|v| v.as_str()).unwrap_or("");
            if native.is_empty() {
                continue;
            }
            let canon = native_to_canon
                .get(native)
                .cloned()
                .unwrap_or_else(|| ondo_canonical_symbol(native));
            let qty = j_f64(f.get("size")).abs();
            let px = j_f64(f.get("price"));
            if qty <= 0.0 || px <= 0.0 {
                continue;
            }
            let fill_id = f
                .get("id")
                .or_else(|| f.get("tradeId"))
                .map(val_to_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("{}:{}:{:.8}:{:.8}", native, now_us(), qty, px));
            if !deduper.lock().insert_if_new(fill_id.clone()) {
                continue;
            }
            let oid = f.get("orderId").map(val_to_str).unwrap_or_default();
            let cloid = f
                .get("clientOrderId")
                .map(val_to_str)
                .filter(|s| !s.is_empty())
                .or_else(|| owned_orders.lock().get(&oid).map(|x| x.1.clone()))
                .unwrap_or_default();
            let side = match f.get("side").and_then(|v| v.as_str()) {
                Some(s) if s.eq_ignore_ascii_case("sell") => Side::Sell,
                _ => Side::Buy,
            };
            let is_maker = f
                .get("liquidity")
                .and_then(|v| v.as_str())
                .map(|s| s.eq_ignore_ascii_case("maker"))
                .unwrap_or(false);
            let fee = j_f64(f.get("fee")).abs();
            let now = now_us();
            let _ = private_tx.send(PrivateEvent::Fill(FillEvent {
                venue: VenueId::Ondo,
                symbol: canon,
                order_id: oid,
                client_order_id: cloid,
                trade_id: fill_id,
                side,
                qty_delta: qty,
                price: px,
                fee_usd: fee,
                is_maker,
                exchange_ts_us: now,
                recv_ts_us: now,
            }));
        }
        return;
    }

    if ch == "ordersPerps" {
        let items: Vec<&Value> = if let Some(arr) = data.as_array() {
            arr.iter().collect()
        } else {
            vec![data]
        };
        for o in items {
            let oid = o.get("id").or_else(|| o.get("orderId")).map(val_to_str).unwrap_or_default();
            if oid.is_empty() {
                continue;
            }
            let native = o.get("market").and_then(|v| v.as_str()).unwrap_or("");
            let canon = native_to_canon
                .get(native)
                .cloned()
                .unwrap_or_else(|| ondo_canonical_symbol(native));
            let cloid = o
                .get("clientOrderId")
                .map(val_to_str)
                .filter(|s| !s.is_empty())
                .or_else(|| owned_orders.lock().get(&oid).map(|x| x.1.clone()))
                .unwrap_or_default();
            let side = match o.get("side").and_then(|v| v.as_str()) {
                Some(s) if s.eq_ignore_ascii_case("sell") => Side::Sell,
                _ => Side::Buy,
            };
            let st_raw = o.get("status").and_then(|v| v.as_str()).unwrap_or("");
            let price = j_f64(o.get("price"));
            let filled = j_f64(o.get("filledSize")).abs();
            let size = j_f64(o.get("size")).abs();
            let rem = j_f64(o.get("remainingSize")).max((size - filled).max(0.0));
            let avg_px = {
                let p = j_f64(o.get("avgFillPrice"));
                if p > 0.0 { Some(p) } else { None }
            };
            let status = map_ondo_status(st_raw, filled, rem);
            if matches!(
                status,
                OrderStatus::Filled | OrderStatus::Canceled | OrderStatus::Rejected
            ) {
                owned_orders.lock().remove(&oid);
            }
            let _ = private_tx.send(PrivateEvent::OrderUpdate(OrderUpdateEvent {
                venue: VenueId::Ondo,
                symbol: canon,
                order_id: oid,
                client_order_id: cloid,
                side,
                status,
                price,
                orig_qty: size,
                filled_qty: filled,
                avg_px,
                reason: None,
                recv_ts_us: now_us(),
            }));
        }
    }
}

fn map_ondo_status(st_raw: &str, filled: f64, rem: f64) -> OrderStatus {
    match st_raw.to_lowercase().as_str() {
        "new" | "open" => {
            if filled > 1e-12 {
                OrderStatus::PartiallyFilled
            } else {
                OrderStatus::Open
            }
        }
        "filled" => OrderStatus::Filled,
        "closed" => {
            if filled > 1e-12 && rem <= 1e-9 {
                OrderStatus::Filled
            } else {
                OrderStatus::Canceled
            }
        }
        "cancelled" | "canceled" | "expired" => OrderStatus::Canceled,
        "rejected" => OrderStatus::Rejected,
        _ => OrderStatus::Unknown,
    }
}

fn parse_ondo_order_ack(
    val: &Value,
    cloid: String,
    is_post_only: bool,
    rtt_us: i64,
) -> SubmitOutcome {
    if val.get("success").and_then(|v| v.as_bool()) == Some(false) {
        let err_msg = val
            .get("error")
            .or_else(|| val.get("message"))
            .map(val_to_str)
            .unwrap_or_else(|| val.to_string());
        let low = err_msg.to_lowercase();
        let is_cross = is_post_only
            && (low.contains("post") || low.contains("cross") || low.contains("immediately"));
        return SubmitOutcome {
            status: if is_cross {
                OrderStatus::WouldCross
            } else {
                OrderStatus::Rejected
            },
            order_id: None,
            client_order_id: cloid,
            filled_qty: 0.0,
            avg_px: None,
            rate_limited: false,
            err: Some(err_msg),
            rtt_us,
        };
    }
    let res = val.get("result").unwrap_or(val);
    let oid = res
        .get("id")
        .or_else(|| res.get("orderId"))
        .map(val_to_str)
        .filter(|s| !s.is_empty());
    let filled = j_f64(res.get("filledSize")).abs();
    let size = j_f64(res.get("size")).abs();
    let rem = j_f64(res.get("remainingSize")).max((size - filled).max(0.0));
    let avg_px = {
        let p = j_f64(res.get("avgFillPrice").or_else(|| res.get("price")));
        if filled > 1e-12 && p > 0.0 {
            Some(p)
        } else {
            None
        }
    };
    let st_raw = res.get("status").and_then(|v| v.as_str()).unwrap_or("open");
    let mut status = map_ondo_status(st_raw, filled, rem);
    if is_post_only && status == OrderStatus::Canceled && filled <= 1e-12 {
        status = OrderStatus::WouldCross;
    }
    SubmitOutcome {
        status,
        order_id: oid,
        client_order_id: cloid,
        filled_qty: filled,
        avg_px,
        rate_limited: false,
        err: if status == OrderStatus::WouldCross {
            Some("would_cross".into())
        } else {
            None
        },
        rtt_us,
    }
}

fn parse_levels(v: Option<&Value>) -> Vec<(f64, f64)> {
    let Some(arr) = v.and_then(|x| x.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for row in arr {
        if let Some(pair) = row.as_array() {
            if pair.len() >= 2 {
                let p = j_f64(Some(&pair[0]));
                let q = j_f64(Some(&pair[1]));
                if p.is_finite() && p > 0.0 && q.is_finite() && q > 0.0 {
                    out.push((p, q));
                }
            }
        }
    }
    out
}

fn decimals_from_step(step: f64) -> u32 {
    if !(step > 0.0 && step.is_finite()) {
        return 4;
    }
    let s = format!("{step:.10}");
    let trimmed = s.trim_end_matches('0');
    match trimmed.find('.') {
        Some(idx) => (trimmed.len() - idx - 1) as u32,
        None => 0,
    }
}

fn fmt_dec(val: f64, decimals: u32) -> String {
    let s = format!("{:.*}", decimals as usize, val);
    if s.contains('.') {
        let t = s.trim_end_matches('0').trim_end_matches('.');
        if t.is_empty() || t == "-0" {
            "0".to_string()
        } else {
            t.to_string()
        }
    } else {
        s
    }
}

fn val_to_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => String::new(),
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

    #[test]
    fn test_ondo_canonical_symbol() {
        assert_eq!(ondo_canonical_symbol("BTC-USD.P"), "BTC");
        assert_eq!(ondo_canonical_symbol("kPEPE-USD.P"), "KPEPE");
        assert_eq!(ondo_canonical_symbol("NVDA-USD.P"), "NVDA");
        assert_eq!(ondo_canonical_symbol("SPCX-USD.P"), "SPCX");
    }

    #[test]
    fn test_ondo_signer_exact_vector() {
        let signer = OndoSigner::new("ondoKeyId_test", "super_secret_123").unwrap();
        let sig = signer.sign_payload("1700000000000GET/v1/perps/balance");
        assert_eq!(
            sig,
            "c52bb0ce2e4f24bb57f4bbd67035bb1f881d6d93be1c33ef1d0e7dc3750a0b49"
        );
    }

    #[test]
    fn test_ondo_ws_book_and_fill() {
        let books: SharedBooks = Arc::new(parking_lot::RwLock::new(HashMap::new()));
        let (mtx, mut mrx) = mpsc::unbounded_channel();
        let (ptx, mut prx) = mpsc::unbounded_channel();
        let deduper = Arc::new(Mutex::new(FillDeduper::new(128)));
        let owned = Arc::new(Mutex::new(HashMap::new()));
        let mut map = HashMap::new();
        map.insert("SOL-USD.P".into(), "SOL".into());

        let bk_msg = json!({
            "channel": "depthBooksPerps",
            "market": "SOL-USD.P",
            "type": "update",
            "data": {
                "time": 1700000001u64,
                "bids": [["61.80", "10.0"], ["61.75", "20.0"]],
                "asks": [["61.85", "8.0"], ["61.90", "15.0"]]
            }
        });
        handle_ondo_ws_msg(&bk_msg, &map, &books, &mtx, &ptx, &deduper, &owned);
        assert!(matches!(mrx.try_recv().unwrap(), MarketEvent::BookUpdated { venue: VenueId::Ondo, .. }));
        let bbo = books.read().get(&(VenueId::Ondo, "SOL".into())).unwrap().bbo().unwrap();
        assert!((bbo.bid_px - 61.80).abs() < 1e-9);
        assert!((bbo.ask_px - 61.85).abs() < 1e-9);

        let fill_msg = json!({
            "channel": "fillsPerps",
            "type": "update",
            "data": {
                "id": "f-999",
                "orderId": "o-123",
                "clientOrderId": "arb-ondo-1",
                "market": "SOL-USD.P",
                "side": "buy",
                "size": "2.0",
                "price": "61.82",
                "fee": "0.0247",
                "liquidity": "maker"
            }
        });
        handle_ondo_ws_msg(&fill_msg, &map, &books, &mtx, &ptx, &deduper, &owned);
        match prx.try_recv().unwrap() {
            PrivateEvent::Fill(f) => {
                assert_eq!(f.venue, VenueId::Ondo);
                assert_eq!(f.symbol, "SOL");
                assert_eq!(f.side, Side::Buy);
                assert_eq!(f.client_order_id, "arb-ondo-1");
                assert!(f.is_maker);
            }
            other => panic!("expected Fill, got {other:?}"),
        }
    }
}
