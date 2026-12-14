use crate::traits::{
    FillDeduper, GridVenue, PlaceLimitReq, SharedBbos, SharedSpecs, SlidingPacer, SubmitOutcome,
    VenueEvent,
};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use grid_core::{
    format_decimal_fixed, now_ms, AccountSnapshot, ExchangeOrder, FillEvent, FundingEvent,
    InstrumentSpec, MarketBbo, OrderPolicy, PositionSnapshot, Side, VenueId,
};
use hmac::{Hmac, Mac};
use parking_lot::Mutex;
use reqwest::Client;
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};

type HmacSha256 = Hmac<Sha256>;

pub const ONDO_MAINNET_REST: &str = "https://api.ondoperps.xyz";
pub const ONDO_MAINNET_WS: &str = "wss://api.ondoperps.xyz/ws";
pub const ONDO_TESTNET_REST: &str = "https://api.ondoperps-sandbox.xyz";
pub const ONDO_TESTNET_WS: &str = "wss://api.ondoperps-sandbox.xyz/ws";
const WS_LOGIN_MSG: &str = "ondo_perps_ws_login";

pub struct OndoSigner {
    pub key_id: String,
    secret: String,
}

impl OndoSigner {
    pub fn new(key_id: &str, secret: &str) -> Self {
        Self {
            key_id: key_id.trim().to_string(),
            secret: secret.trim().to_string(),
        }
    }

    pub fn sign_hex(&self, msg: &str) -> String {
        let mut mac =
            HmacSha256::new_from_slice(self.secret.as_bytes()).expect("HMAC accepts any key size");
        mac.update(msg.as_bytes());
        hex::encode(mac.finalize().into_bytes())
    }

    pub fn rest_headers(&self, method: &str, path_qs: &str, body: &str) -> [(String, String); 3] {
        let ts = now_ms().to_string();
        let msg = format!("{}{}{}{}", ts, method.to_uppercase(), path_qs, body);
        [
            ("ONDO-KEY-ID".into(), self.key_id.clone()),
            ("ONDO-TIMESTAMP".into(), ts),
            ("ONDO-SIGN".into(), self.sign_hex(&msg)),
        ]
    }

    pub fn ws_login_payload(&self) -> Value {
        let ts = now_ms().to_string();
        let sig = self.sign_hex(&format!("{ts}{WS_LOGIN_MSG}"));
        json!({
            "op": "login",
            "args": {
                "key": self.key_id,
                "time": ts,
                "sign": sig,
            }
        })
    }
}

pub struct OndoVenue {
    http: Client,
    rest_url: String,
    ws_url: String,
    signer: Option<Arc<OndoSigner>>,
    specs: SharedSpecs,
    bbos: SharedBbos,
    pacer: SlidingPacer,
    stream_ok: Arc<AtomicBool>,
    deduper: Arc<Mutex<FillDeduper>>,
}

impl OndoVenue {
    pub fn new(
        is_mainnet: bool,
        key_id: Option<&str>,
        secret: Option<&str>,
        specs: SharedSpecs,
        bbos: SharedBbos,
    ) -> Result<Self> {
        let signer = match (key_id, secret) {
            (Some(k), Some(s)) if !k.trim().is_empty() && !s.trim().is_empty() => {
                Some(Arc::new(OndoSigner::new(k, s)))
            }
            _ => None,
        };
        let http = Client::builder()
            .pool_idle_timeout(Duration::from_secs(60))
            .tcp_keepalive(Duration::from_secs(20))
            .timeout(Duration::from_secs(12))
            .user_agent("perp-grid-rs/0.1")
            .build()?;

        Ok(Self {
            http,
            rest_url: if is_mainnet {
                ONDO_MAINNET_REST.into()
            } else {
                ONDO_TESTNET_REST.into()
            },
            ws_url: if is_mainnet {
                ONDO_MAINNET_WS.into()
            } else {
                ONDO_TESTNET_WS.into()
            },
            signer,
            specs,
            bbos,
            pacer: SlidingPacer::new(15, Duration::from_secs(10), Duration::from_millis(300)),
            stream_ok: Arc::new(AtomicBool::new(false)),
            deduper: Arc::new(Mutex::new(FillDeduper::new(4096))),
        })
    }

    async fn request(
        &self,
        method: &str,
        path_qs: &str,
        body: Option<&Value>,
        signed: bool,
    ) -> Result<(u16, Value)> {
        self.pacer.acquire().await;
        let body_str = body
            .map(|b| serde_json::to_string(b).unwrap_or_default())
            .unwrap_or_default();
        let url = format!("{}{}", self.rest_url, path_qs);
        let mut rb = match method {
            "GET" => self.http.get(&url),
            "POST" => self.http.post(&url),
            "DELETE" => self.http.delete(&url),
            _ => return Err(anyhow!("unsupported method {method}")),
        };
        if !body_str.is_empty() {
            rb = rb
                .header("Content-Type", "application/json")
                .body(body_str.clone());
        }
        if signed {
            let signer = self
                .signer
                .as_ref()
                .ok_or_else(|| anyhow!("Ondo credentials not configured"))?;
            for (k, v) in signer.rest_headers(method, path_qs, &body_str) {
                rb = rb.header(k, v);
            }
        }
        let resp = rb.send().await?;
        let status = resp.status().as_u16();
        if status == 429 {
            self.pacer.note_cooldown(Duration::from_secs(20));
            return Ok((429, json!({"success": false, "error_code": "RATE_LIMITED"})));
        }
        let val: Value = resp.json().await.unwrap_or_else(|_| json!({}));
        Ok((status, val))
    }

    fn unwrap(body: &Value) -> Result<&Value> {
        if body.get("success").and_then(|v| v.as_bool()) == Some(false) {
            let code = body
                .get("error_code")
                .and_then(|v| v.as_str())
                .unwrap_or("ONDO_ERROR");
            let msg = body.get("error").and_then(|v| v.as_str()).unwrap_or("");
            return Err(anyhow!("{code}: {msg}"));
        }
        body.get("result")
            .ok_or_else(|| anyhow!("Ondo response missing result: {body}"))
    }

    fn get_spec(&self, symbol: &str) -> Result<InstrumentSpec> {
        self.specs
            .read()
            .get(&(VenueId::Ondo, symbol.to_string()))
            .cloned()
            .ok_or_else(|| anyhow!("Ondo spec not loaded: {symbol}"))
    }
}

fn j_f64(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

#[async_trait]
impl GridVenue for OndoVenue {
    fn venue_id(&self) -> VenueId {
        VenueId::Ondo
    }

    fn has_credentials(&self) -> bool {
        self.signer.is_some()
    }

    fn is_stream_healthy(&self) -> bool {
        self.stream_ok.load(Ordering::Relaxed)
    }

    async fn load_markets(&self) -> Result<Vec<InstrumentSpec>> {
        let (_, val) = self.request("GET", "/v1/markets", None, false).await?;
        let res = Self::unwrap(&val)?;
        let rows = res
            .get("perps")
            .and_then(|p| p.get("tradingPairs"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut specs_out = Vec::new();
        let mut s_guard = self.specs.write();
        let mut b_guard = self.bbos.write();
        let ts = now_ms();

        for (idx, row) in rows.iter().enumerate() {
            if row.get("tradingState").and_then(|v| v.as_str()) != Some("TRADING")
                || row.get("disabled").and_then(|v| v.as_bool()).unwrap_or(false)
            {
                continue;
            }
            let Some(sym) = row.get("market").and_then(|v| v.as_str()) else {
                continue;
            };
            let tick = j_f64(row.get("quoteIncrement"));
            let step = j_f64(row.get("baseIncrement"));
            if tick <= 0.0 || step <= 0.0 {
                continue;
            }
            let min_qty = j_f64(row.get("minSize")).max(step);
            let min_notional = j_f64(row.get("minNotional")).max(5.0);
            let max_lev = row
                .get("marginInfo")
                .and_then(|v| v.as_array())
                .and_then(|a| a.first())
                .map(|m| j_f64(m.get("maxLeverage")).round().max(1.0) as u32)
                .unwrap_or(10);
            let maker_bps = j_f64(row.get("makerFee")) * 1e4;
            let taker_bps = j_f64(row.get("takerFee")) * 1e4;
            let base = sym
                .trim_end_matches("-USD.P")
                .trim_end_matches("-USD")
                .to_string();
            let spec = InstrumentSpec {
                venue: VenueId::Ondo,
                symbol: sym.to_string(),
                base_asset: base,
                quote_asset: "USDC".into(),
                tick_size: tick,
                qty_step: step,
                price_decimals: grid_core::decimals_for_step(tick),
                size_decimals: grid_core::decimals_for_step(step),
                min_qty,
                min_notional,
                max_leverage: max_lev,
                maker_fee_bps: maker_bps,
                taker_fee_bps: taker_bps,
                market_id: idx as i64,
            };
            s_guard.insert((VenueId::Ondo, sym.to_string()), spec.clone());
            specs_out.push(spec);

            let mark = j_f64(
                row.get("markPrice")
                    .or_else(|| row.get("lastPrice"))
                    .or_else(|| row.get("price")),
            );
            let bid = j_f64(row.get("bid"));
            let ask = j_f64(row.get("ask"));
            if mark > 0.0 || (bid > 0.0 && ask > 0.0) {
                b_guard.insert(
                    (VenueId::Ondo, sym.to_string()),
                    MarketBbo {
                        bid: if bid > 0.0 { bid } else { mark },
                        ask: if ask > 0.0 { ask } else { mark },
                        mark: if mark > 0.0 { mark } else { (bid + ask) * 0.5 },
                        ts_ms: ts,
                    },
                );
            }
        }
        Ok(specs_out)
    }

    async fn fetch_bbo(&self, symbol: &str) -> Result<MarketBbo> {
        if let Some(cached) = self.bbos.read().get(&(VenueId::Ondo, symbol.to_string())) {
            if now_ms() - cached.ts_ms < 3_000 && cached.is_valid() {
                return Ok(*cached);
            }
        }
        let _ = self.load_markets().await?;
        self.bbos
            .read()
            .get(&(VenueId::Ondo, symbol.to_string()))
            .copied()
            .ok_or_else(|| anyhow!("Ondo BBO missing for {symbol}"))
    }

    async fn fetch_account_snapshot(&self) -> Result<AccountSnapshot> {
        let (_, bal_body) = self.request("GET", "/v1/perps/balance", None, true).await?;
        let bal = Self::unwrap(&bal_body)?;
        let equity = j_f64(bal.get("marginBalance"));
        let free = j_f64(bal.get("availableMargin"));
        let used = (equity - free).max(0.0);

        let (_, pos_body) = self
            .request("GET", "/v1/perps/positions", None, true)
            .await?;
        let pos_rows = Self::unwrap(&pos_body)?
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut positions = HashMap::new();
        for p in pos_rows {
            let Some(sym) = p.get("market").and_then(|v| v.as_str()) else {
                continue;
            };
            let size = j_f64(p.get("netQuantity")).abs();
            if size < 1e-12 {
                continue;
            }
            let dir = p.get("direction").and_then(|v| v.as_str()).unwrap_or("");
            let qty = if dir.eq_ignore_ascii_case("short") {
                -size
            } else {
                size
            };
            positions.insert(
                sym.to_string(),
                PositionSnapshot {
                    symbol: sym.to_string(),
                    qty,
                    entry_price: j_f64(p.get("averageEntryPrice").or_else(|| p.get("entryPrice"))),
                    mark_price: j_f64(p.get("markPrice")),
                    unrealized_pnl: j_f64(p.get("unrealizedPnl")),
                    liquidation_price: p
                        .get("liquidationPrice")
                        .map(|v| j_f64(Some(v)))
                        .filter(|&x| x > 0.0),
                    leverage: None,
                },
            );
        }
        Ok(AccountSnapshot {
            venue: VenueId::Ondo,
            equity_usd: equity,
            free_margin_usd: free,
            margin_used_usd: used,
            positions,
            ts_ms: now_ms(),
        })
    }

    async fn fetch_open_orders(&self, symbol: Option<&str>) -> Result<Vec<ExchangeOrder>> {
        let path_qs = match symbol {
            Some(s) => format!("/v1/perps/orders?market={s}"),
            None => "/v1/perps/orders".to_string(),
        };
        let (_, body) = self.request("GET", &path_qs, None, true).await?;
        let rows = Self::unwrap(&body)?
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::new();
        for r in rows {
            let status = r.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if !matches!(status, "open" | "partiallyFilled") {
                continue;
            }
            let sym = r
                .get("market")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let oid = r
                .get("orderId")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            if oid.is_empty() {
                continue;
            }
            let side = if r.get("side").and_then(|v| v.as_str()) == Some("sell") {
                Side::Sell
            } else {
                Side::Buy
            };
            out.push(ExchangeOrder {
                venue: VenueId::Ondo,
                symbol: sym,
                order_id: oid,
                client_order_id: r
                    .get("clientOrderId")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                side,
                price: j_f64(r.get("price")),
                qty: j_f64(r.get("size")).abs(),
                filled_qty: j_f64(r.get("filledSize")).abs(),
                reduce_only: r
                    .get("reduceOnly")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                is_stop: false,
                trigger_price: None,
                status: status.to_string(),
                ts_ms: now_ms(),
            });
        }
        Ok(out)
    }

    async fn fetch_funding_payments(
        &self,
        symbol: Option<&str>,
        since_ms: i64,
    ) -> Result<Vec<FundingEvent>> {
        if self.signer.is_none() {
            return Ok(Vec::new());
        }
        let path_qs = match symbol {
            Some(s) => format!("/v1/perps/funding_fees?market={s}"),
            None => "/v1/perps/funding_fees".to_string(),
        };
        let (_, body) = self.request("GET", &path_qs, None, true).await?;
        let rows = Self::unwrap(&body)?
            .as_array()
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::new();
        for r in rows {
            let sym = r
                .get("market")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            let ts = r.get("time").and_then(|v| v.as_i64()).unwrap_or(0);
            if ts < since_ms {
                continue;
            }
            let pid = r
                .get("id")
                .and_then(|v| v.as_str().map(|s| s.to_string()).or_else(|| v.as_i64().map(|n| n.to_string())))
                .unwrap_or_else(|| ts.to_string());
            out.push(FundingEvent {
                venue: VenueId::Ondo,
                symbol: sym.to_string(),
                payment_id: format!("ondo:{pid}"),
                amount_usd: j_f64(r.get("payment")),
                ts_ms: ts,
            });
        }
        Ok(out)
    }

    async fn place_limit(&self, req: PlaceLimitReq) -> SubmitOutcome {
        let spec = match self.get_spec(&req.symbol) {
            Ok(s) => s,
            Err(e) => return SubmitOutcome::err(req.client_order_id, e.to_string()),
        };
        let mut payload = json!({
            "side": req.side.as_str(),
            "market": req.symbol,
            "size": format_decimal_fixed(req.qty, spec.size_decimals),
            "price": format_decimal_fixed(req.price, spec.price_decimals),
            "type": "limit",
            "clientOrderId": req.client_order_id,
        });
        if req.is_ioc {
            payload["timeInForce"] = json!("IOC");
        } else if req.policy == OrderPolicy::PostOnly {
            payload["postOnly"] = json!(true);
            payload["timeInForce"] = json!("GTC");
        } else {
            payload["timeInForce"] = json!("GTC");
        }
        if req.reduce_only {
            payload["reduceOnly"] = json!(true);
        }
        match self
            .request("POST", "/v1/perps/orders", Some(&payload), true)
            .await
        {
            Ok((429, _)) => SubmitOutcome::rate_limit(req.client_order_id, "ondo_429"),
            Ok((_, body)) => match Self::unwrap(&body) {
                Ok(res) => {
                    let oid = res
                        .get("orderId")
                        .and_then(|v| v.as_str())
                        .unwrap_or(&req.client_order_id)
                        .to_string();
                    let mut out = SubmitOutcome::ok(oid, req.client_order_id);
                    out.filled_qty = j_f64(res.get("filledSize")).abs();
                    out
                }
                Err(e) => {
                    let s = e.to_string();
                    if s.to_ascii_lowercase().contains("post")
                        || s.to_ascii_lowercase().contains("cross")
                    {
                        SubmitOutcome::post_only_cross(req.client_order_id)
                    } else {
                        SubmitOutcome::err(req.client_order_id, s)
                    }
                }
            },
            Err(e) => SubmitOutcome::err(req.client_order_id, e.to_string()),
        }
    }

    async fn cancel_order(
        &self,
        _symbol: &str,
        order_id: &str,
        _client_order_id: Option<&str>,
    ) -> Result<()> {
        let (_, body) = self
            .request("DELETE", &format!("/v1/perps/orders/{order_id}"), None, true)
            .await?;
        let _ = Self::unwrap(&body);
        Ok(())
    }

    async fn cancel_all(&self, symbol: Option<&str>) -> Result<()> {
        let open = self.fetch_open_orders(symbol).await?;
        for o in open {
            let _ = self.cancel_order(&o.symbol, &o.order_id, None).await;
        }
        Ok(())
    }

    async fn start_streams(
        self: Arc<Self>,
        symbols: Vec<String>,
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
                    if !symbols.is_empty() {
                        let sub = json!({
                            "op": "subscribe",
                            "channel": "depthBooksPerps",
                            "markets": symbols,
                        });
                        let _ = write.send(Message::Text(sub.to_string().into())).await;
                    }
                    if let Some(signer) = self.signer.as_ref() {
                        let login = signer.ws_login_payload();
                        let _ = write.send(Message::Text(login.to_string().into())).await;
                    }
                    self.stream_ok.store(true, Ordering::Relaxed);
                    let _ = tx.send(VenueEvent::StreamUp(VenueId::Ondo)).await;
                    info!("[ondo] WS connected ({} symbols)", symbols.len());

                    let mut ping = tokio::time::interval(Duration::from_secs(30));
                    ping.tick().await;
                    let mut subscribed_private = false;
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
                                            if val.get("type").and_then(|v| v.as_str()) == Some("loggedIn") && !subscribed_private {
                                                subscribed_private = true;
                                                for ch in ["fillsPerps", "ordersPerps"] {
                                                    let sub = json!({"op": "subscribe", "channel": ch, "markets": symbols});
                                                    let _ = write.send(Message::Text(sub.to_string().into())).await;
                                                }
                                                continue;
                                            }
                                            self.handle_ws_msg(&val, &tx).await;
                                        }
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
                            venue: VenueId::Ondo,
                            reason: "ws_disconnected".into(),
                        })
                        .await;
                }
                Err(e) => warn!("[ondo] WS connect error: {e}; retrying in {:?}", backoff),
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

impl OndoVenue {
    async fn handle_ws_msg(&self, val: &Value, tx: &mpsc::Sender<VenueEvent>) {
        let ch = val.get("channel").and_then(|v| v.as_str()).unwrap_or("");
        let Some(arr) = val.get("data").and_then(|v| v.as_array()) else {
            return;
        };
        match ch {
            "depthBooksPerps" => {
                for d in arr {
                    let Some(sym) = d.get("market").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    let bid = d
                        .get("bids")
                        .and_then(|v| v.as_array())
                        .and_then(|a| a.first())
                        .and_then(|l| l.as_array())
                        .and_then(|l| l.first())
                        .map(|v| j_f64(Some(v)))
                        .unwrap_or(0.0);
                    let ask = d
                        .get("asks")
                        .and_then(|v| v.as_array())
                        .and_then(|a| a.first())
                        .and_then(|l| l.as_array())
                        .and_then(|l| l.first())
                        .map(|v| j_f64(Some(v)))
                        .unwrap_or(0.0);
                    if bid > 0.0 && ask > 0.0 {
                        let bbo = MarketBbo {
                            bid,
                            ask,
                            mark: (bid + ask) * 0.5,
                            ts_ms: now_ms(),
                        };
                        self.bbos
                            .write()
                            .insert((VenueId::Ondo, sym.to_string()), bbo);
                        let _ = tx.try_send(VenueEvent::BboUpdated {
                            venue: VenueId::Ondo,
                            symbol: sym.to_string(),
                            bbo,
                        });
                    }
                }
            }
            "fillsPerps" => {
                for d in arr {
                    let sym = d
                        .get("market")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let oid = d
                        .get("orderId")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let fid = d
                        .get("id")
                        .and_then(|v| {
                            v.as_str()
                                .map(|s| s.to_string())
                                .or_else(|| v.as_i64().map(|n| n.to_string()))
                        })
                        .unwrap_or_default();
                    if oid.is_empty() || fid.is_empty() {
                        continue;
                    }
                    if !self
                        .deduper
                        .lock()
                        .insert_if_new(format!("ondo:{oid}:{fid}"))
                    {
                        continue;
                    }
                    let qty = j_f64(d.get("size")).abs();
                    let px = j_f64(d.get("price"));
                    if qty <= 0.0 || px <= 0.0 {
                        continue;
                    }
                    let side = if d.get("side").and_then(|v| v.as_str()) == Some("sell") {
                        Side::Sell
                    } else {
                        Side::Buy
                    };
                    let _ = tx
                        .send(VenueEvent::Fill(FillEvent {
                            venue: VenueId::Ondo,
                            symbol: sym,
                            fill_id: fid,
                            order_id: oid,
                            client_order_id: d
                                .get("clientOrderId")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            side,
                            price: px,
                            qty,
                            fee_usd: j_f64(d.get("fee")),
                            is_maker: true,
                            ts_ms: now_ms(),
                        }))
                        .await;
                }
            }
            "ordersPerps" => {
                for d in arr {
                    let status = d.get("status").and_then(|v| v.as_str()).unwrap_or("");
                    if matches!(status, "fullyfilled" | "canceled" | "rejected") {
                        let sym = d
                            .get("market")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string();
                        let oid = d
                            .get("orderId")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string();
                        if !sym.is_empty() && !oid.is_empty() {
                            let _ = tx
                                .send(VenueEvent::OrderClosed {
                                    venue: VenueId::Ondo,
                                    symbol: sym,
                                    order_id: oid,
                                    client_order_id: d
                                        .get("clientOrderId")
                                        .and_then(|v| v.as_str())
                                        .map(|s| s.to_string()),
                                    status: status.to_string(),
                                })
                                .await;
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ondo_hmac_sha256_vector() {
        let signer = OndoSigner::new("ondoKeyId_test", "super_secret_123");
        // Verify deterministic HMAC-SHA256 matches Python hashlib/hmac
        let sig = signer.sign_hex("1700000000000GET/v1/perps/balance");
        assert_eq!(sig.len(), 64);
        assert_eq!(
            sig,
            "c52bb0ce2e4f24bb57f4bbd67035bb1f881d6d93be1c33ef1d0e7dc3750a0b49"
        );
    }
}
