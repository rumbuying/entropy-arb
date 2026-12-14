use crate::traits::{
    FillDeduper, GridVenue, PlaceLimitReq, SharedBbos, SharedSpecs, SlidingPacer, SubmitOutcome,
    VenueEvent,
};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use ed25519_dalek::{Signer as _, SigningKey};
use futures_util::{SinkExt, StreamExt};
use grid_core::{
    format_decimal_fixed, now_ms, now_ns, AccountSnapshot, ExchangeOrder, FillEvent,
    InstrumentSpec, MarketBbo, OrderPolicy, PositionSnapshot, Side, VenueId,
};
use parking_lot::{Mutex, RwLock};
use reqwest::Client;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};

pub const ARCUS_REST_URL: &str = "https://api.arcus.xyz";
pub const ARCUS_WS_URL: &str = "wss://api.arcus.xyz/v1/ws";

pub struct ArcusSigner {
    pub address: String,
    pub pub_hex: String,
    pub account_index: i64,
    signing_key: SigningKey,
}

impl ArcusSigner {
    pub fn from_creds(
        address: &str,
        api_key_hex: &str,
        secret_hex: &str,
        account_index: i64,
    ) -> Result<Self> {
        let addr = address.trim().to_lowercase();
        let pub_hex = api_key_hex
            .trim()
            .to_lowercase()
            .trim_start_matches("0x")
            .to_string();
        let sk_bytes = hex::decode(secret_hex.trim().to_lowercase().trim_start_matches("0x"))
            .map_err(|e| anyhow!("invalid ARCUS_SECRET_KEY hex: {e}"))?;
        if sk_bytes.len() != 32 && sk_bytes.len() != 64 {
            return Err(anyhow!("ARCUS_SECRET_KEY must be 32 or 64 bytes"));
        }
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&sk_bytes[..32]);
        let signing_key = SigningKey::from_bytes(&seed);
        let derived = hex::encode(signing_key.verifying_key().to_bytes());
        if derived != pub_hex {
            return Err(anyhow!(
                "Arcus API key mismatch: derived {derived} vs configured {pub_hex}"
            ));
        }
        Ok(Self {
            address: addr,
            pub_hex,
            account_index,
            signing_key,
        })
    }

    pub fn canonical_json(map: &BTreeMap<&'static str, Value>) -> String {
        let mut obj = Map::new();
        for (k, v) in map {
            obj.insert((*k).to_string(), v.clone());
        }
        serde_json::to_string(&Value::Object(obj)).unwrap_or_else(|_| "{}".into())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn headers_typed(
        &self,
        op: i64,
        market_id: i64,
        client_time_ns: i64,
        good_til_ns: i64,
        order_side: Option<i64>,
        price_ticks: Option<i64>,
        qty_quantums: Option<i64>,
        reduce_only: Option<bool>,
        tif_enum: Option<i64>,
        client_id: Option<&str>,
        order_id: Option<&str>,
    ) -> [(String, String); 3] {
        let mut p: BTreeMap<&'static str, Value> = BTreeMap::new();
        p.insert("ad", json!(self.address));
        p.insert("ai", json!(self.account_index));
        p.insert("ct", json!(client_time_ns));
        p.insert("m", json!(market_id));
        p.insert("op", json!(op));
        p.insert("v", json!(1));
        if op == 1 || op == 3 {
            p.insert("g", json!(good_til_ns));
        }
        if let Some(cid) = client_id {
            if !cid.is_empty() {
                p.insert("c", json!(cid));
            }
        }
        if op == 1 || op == 3 {
            p.insert("p", json!(price_ticks.unwrap_or(0)));
            p.insert("q", json!(qty_quantums.unwrap_or(0)));
            p.insert("r", json!(if reduce_only.unwrap_or(false) { 1 } else { 0 }));
            p.insert("s", json!(order_side.unwrap_or(0)));
            p.insert("t", json!(tif_enum.unwrap_or(3)));
        }
        if (op == 2 || op == 3) && order_id.map(|s| !s.is_empty()).unwrap_or(false) {
            p.insert("id", json!(order_id.unwrap()));
        }
        let canon = Self::canonical_json(&p);
        let sig = hex::encode(self.signing_key.sign(canon.as_bytes()).to_bytes());
        [
            ("X-API-Key".into(), self.pub_hex.clone()),
            ("X-Timestamp".into(), client_time_ns.to_string()),
            ("X-Signature".into(), sig),
        ]
    }

    pub fn headers_legacy(
        &self,
        action: &str,
        body: &BTreeMap<&'static str, Value>,
        ts_ns: i64,
    ) -> [(String, String); 3] {
        let canon = Self::canonical_json(body);
        let msg = format!("{ts_ns}{action}{canon}");
        let sig = hex::encode(self.signing_key.sign(msg.as_bytes()).to_bytes());
        [
            ("X-API-Key".into(), self.pub_hex.clone()),
            ("X-Timestamp".into(), ts_ns.to_string()),
            ("X-Signature".into(), sig),
        ]
    }
}

pub struct ArcusVenue {
    http: Client,
    signer: Option<Arc<ArcusSigner>>,
    specs: SharedSpecs,
    bbos: SharedBbos,
    market_id_to_sym: Arc<RwLock<HashMap<i64, String>>>,
    last_ts_ns: AtomicI64,
    pacer: SlidingPacer,
    stream_ok: Arc<AtomicBool>,
    deduper: Arc<Mutex<FillDeduper>>,
}

impl ArcusVenue {
    pub fn new(
        address: Option<&str>,
        api_key: Option<&str>,
        secret_key: Option<&str>,
        account_index: i64,
        specs: SharedSpecs,
        bbos: SharedBbos,
    ) -> Result<Self> {
        let signer = match (address, api_key, secret_key) {
            (Some(a), Some(k), Some(s))
                if !a.trim().is_empty() && !k.trim().is_empty() && !s.trim().is_empty() =>
            {
                Some(Arc::new(ArcusSigner::from_creds(a, k, s, account_index)?))
            }
            _ => None,
        };
        let http = Client::builder()
            .pool_idle_timeout(Duration::from_secs(75))
            .tcp_keepalive(Duration::from_secs(20))
            .timeout(Duration::from_secs(10))
            .user_agent("perp-grid-rs/0.1")
            .build()?;

        Ok(Self {
            http,
            signer,
            specs,
            bbos,
            market_id_to_sym: Arc::new(RwLock::new(HashMap::new())),
            last_ts_ns: AtomicI64::new(0),
            // Proven safe Arcus pacer: <= 20 req / 10s, >= 250ms spacing
            pacer: SlidingPacer::new(20, Duration::from_secs(10), Duration::from_millis(250)),
            stream_ok: Arc::new(AtomicBool::new(false)),
            deduper: Arc::new(Mutex::new(FillDeduper::new(4096))),
        })
    }

    fn next_ts_ns(&self) -> i64 {
        let now = now_ns();
        loop {
            let cur = self.last_ts_ns.load(Ordering::Relaxed);
            let next = now.max(cur + 1);
            if self
                .last_ts_ns
                .compare_exchange_weak(cur, next, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                return next;
            }
        }
    }

    fn get_spec(&self, symbol: &str) -> Result<InstrumentSpec> {
        self.specs
            .read()
            .get(&(VenueId::Arcus, symbol.to_string()))
            .cloned()
            .ok_or_else(|| anyhow!("Arcus spec not loaded: {symbol}"))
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
impl GridVenue for ArcusVenue {
    fn venue_id(&self) -> VenueId {
        VenueId::Arcus
    }

    fn has_credentials(&self) -> bool {
        self.signer.is_some()
    }

    fn is_stream_healthy(&self) -> bool {
        self.stream_ok.load(Ordering::Relaxed)
    }

    async fn load_markets(&self) -> Result<Vec<InstrumentSpec>> {
        let val: Value = self
            .http
            .get(format!("{ARCUS_REST_URL}/v1/markets"))
            .send()
            .await?
            .json()
            .await?;
        let rows = val
            .get("markets")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut specs_out = Vec::new();
        let mut s_guard = self.specs.write();
        let mut m_guard = self.market_id_to_sym.write();
        let mut b_guard = self.bbos.write();
        let ts = now_ms();

        for row in rows {
            if row.get("status").and_then(|v| v.as_str()) != Some("ONLINE") {
                continue;
            }
            let Some(sym) = row.get("marketDisplayName").and_then(|v| v.as_str()) else {
                continue;
            };
            let mid = row.get("marketId").and_then(|v| v.as_i64()).unwrap_or(-1);
            let tick = j_f64(row.get("tickSize"));
            let step = j_f64(row.get("stepSize"));
            if mid < 0 || tick <= 0.0 || step <= 0.0 {
                continue;
            }
            let min_qty = j_f64(row.get("minOrderSize")).max(step);
            let min_notional = j_f64(row.get("minOrderNotional")).max(5.0);
            let imf = j_f64(row.get("initialMarginFraction"));
            let max_lev = if imf > 0.0 {
                (1.0 / imf).floor().clamp(1.0, 50.0) as u32
            } else {
                10
            };
            let maker_bps = j_f64(row.get("makerFeeRate").or_else(|| row.get("makerFee"))) * 1e4;
            let taker_bps = j_f64(row.get("takerFeeRate").or_else(|| row.get("takerFee"))) * 1e4;
            let spec = InstrumentSpec {
                venue: VenueId::Arcus,
                symbol: sym.to_string(),
                base_asset: sym.trim_end_matches("-USD").to_string(),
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
                market_id: mid,
            };
            s_guard.insert((VenueId::Arcus, sym.to_string()), spec.clone());
            m_guard.insert(mid, sym.to_string());
            specs_out.push(spec);

            let mark = j_f64(
                row.get("markPx")
                    .or_else(|| row.get("markPrice"))
                    .or_else(|| row.get("oraclePrice")),
            );
            let bid = j_f64(row.get("bestBid"));
            let ask = j_f64(row.get("bestAsk"));
            if mark > 0.0 || (bid > 0.0 && ask > 0.0) {
                b_guard.insert(
                    (VenueId::Arcus, sym.to_string()),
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
        if let Some(cached) = self.bbos.read().get(&(VenueId::Arcus, symbol.to_string())) {
            if now_ms() - cached.ts_ms < 3_000 && cached.is_valid() {
                return Ok(*cached);
            }
        }
        let _ = self.load_markets().await?;
        self.bbos
            .read()
            .get(&(VenueId::Arcus, symbol.to_string()))
            .copied()
            .ok_or_else(|| anyhow!("Arcus BBO missing for {symbol}"))
    }

    async fn fetch_account_snapshot(&self) -> Result<AccountSnapshot> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("Arcus credentials not configured"))?;
        let acct: Value = self
            .http
            .get(format!("{ARCUS_REST_URL}/v1/account"))
            .query(&[
                ("address", signer.address.as_str()),
                ("accountIndex", &signer.account_index.to_string()),
            ])
            .send()
            .await?
            .json()
            .await?;
        let equity = j_f64(acct.get("equity"));
        let free = j_f64(acct.get("freeCollateral"));
        let used = (equity - free).max(0.0);

        let pos_val: Value = self
            .http
            .get(format!("{ARCUS_REST_URL}/v1/positions"))
            .query(&[
                ("address", signer.address.as_str()),
                ("accountIndex", &signer.account_index.to_string()),
            ])
            .send()
            .await?
            .json()
            .await?;
        let mut positions = HashMap::new();
        let rows: Vec<Value> = match pos_val.get("positions") {
            Some(Value::Array(a)) => a.clone(),
            Some(Value::Object(m)) => m.values().cloned().collect(),
            _ => Vec::new(),
        };
        for p in rows {
            let size = j_f64(p.get("size")).abs();
            if size < 1e-12 {
                continue;
            }
            let sym = p
                .get("marketDisplayName")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| {
                    let mid = p.get("marketId").and_then(|v| v.as_i64())?;
                    self.market_id_to_sym.read().get(&mid).cloned()
                })
                .unwrap_or_default();
            if sym.is_empty() {
                continue;
            }
            let is_short = p
                .get("side")
                .and_then(|v| v.as_str())
                .map(|s| s.eq_ignore_ascii_case("SHORT"))
                .unwrap_or(false);
            let qty = if is_short { -size } else { size };
            positions.insert(
                sym.clone(),
                PositionSnapshot {
                    symbol: sym,
                    qty,
                    entry_price: j_f64(p.get("entryPrice")),
                    mark_price: j_f64(p.get("markPrice").or_else(|| p.get("entryPrice"))),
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
            venue: VenueId::Arcus,
            equity_usd: equity,
            free_margin_usd: free,
            margin_used_usd: used,
            positions,
            ts_ms: now_ms(),
        })
    }

    async fn fetch_open_orders(&self, symbol: Option<&str>) -> Result<Vec<ExchangeOrder>> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("Arcus credentials not configured"))?;
        let val: Value = self
            .http
            .get(format!("{ARCUS_REST_URL}/v1/openOrders"))
            .query(&[
                ("address", signer.address.as_str()),
                ("accountIndex", &signer.account_index.to_string()),
            ])
            .send()
            .await?
            .json()
            .await?;
        let arr = val
            .get("openOrders")
            .or_else(|| val.get("orders"))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::new();
        for o in arr {
            let sym = o
                .get("marketDisplayName")
                .or_else(|| o.get("market"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| {
                    let mid = o.get("marketId").and_then(|v| v.as_i64())?;
                    self.market_id_to_sym.read().get(&mid).cloned()
                })
                .unwrap_or_default();
            if let Some(target) = symbol {
                if sym != target {
                    continue;
                }
            }
            let oid = o
                .get("orderId")
                .or_else(|| o.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let cloid = o
                .get("clientId")
                .or_else(|| o.get("clientOrderId"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let side_str = o.get("side").and_then(|v| v.as_str()).unwrap_or("BUY");
            let side = if side_str.eq_ignore_ascii_case("SELL") {
                Side::Sell
            } else {
                Side::Buy
            };
            if oid.is_empty() {
                continue;
            }
            out.push(ExchangeOrder {
                venue: VenueId::Arcus,
                symbol: sym,
                order_id: oid,
                client_order_id: cloid,
                side,
                price: j_f64(o.get("price")),
                qty: j_f64(o.get("size").or_else(|| o.get("quantity"))).abs(),
                filled_qty: j_f64(o.get("filledSize").or_else(|| o.get("filled"))).abs(),
                reduce_only: o
                    .get("reduceOnly")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                is_stop: false,
                trigger_price: None,
                status: o
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("OPEN")
                    .to_string(),
                ts_ms: now_ms(),
            });
        }
        Ok(out)
    }

    async fn place_limit(&self, req: PlaceLimitReq) -> SubmitOutcome {
        let Some(signer) = self.signer.as_ref() else {
            return SubmitOutcome::err(req.client_order_id, "arcus signer not configured");
        };
        let spec = match self.get_spec(&req.symbol) {
            Ok(s) => s,
            Err(e) => return SubmitOutcome::err(req.client_order_id, e.to_string()),
        };
        self.pacer.acquire().await;
        let ts_ns = self.next_ts_ns();
        let good_til_ns = ts_ns + 7 * 86_400 * 1_000_000_000i64;
        let px_ticks = (req.price / spec.tick_size).round() as i64;
        let qty_q = (req.qty / spec.qty_step).round() as i64;
        let side_i = if req.side == Side::Buy { 0 } else { 1 };
        let (tif_str, tif_enum) = if req.is_ioc {
            ("IOC", 2)
        } else {
            match req.policy {
                OrderPolicy::PostOnly => ("ALO", 3),
                OrderPolicy::Gtc => ("GTT", 0),
            }
        };
        let headers = signer.headers_typed(
            1,
            spec.market_id,
            ts_ns,
            good_til_ns,
            Some(side_i),
            Some(px_ticks),
            Some(qty_q),
            Some(req.reduce_only),
            Some(tif_enum),
            Some(&req.client_order_id),
            None,
        );
        let body = json!({
            "address": signer.address,
            "accountIndex": signer.account_index,
            "marketId": spec.market_id,
            "side": if req.side == Side::Buy { "BUY" } else { "SELL" },
            "price": format_decimal_fixed(req.price, spec.price_decimals),
            "size": format_decimal_fixed(req.qty, spec.size_decimals),
            "timeInForce": tif_str,
            "reduceOnly": req.reduce_only,
            "clientId": req.client_order_id,
            "goodTilTimeNs": good_til_ns,
        });
        let mut rb = self
            .http
            .post(format!("{ARCUS_REST_URL}/v1/order"))
            .json(&body);
        for (k, v) in headers {
            rb = rb.header(k, v);
        }
        match rb.send().await {
            Ok(resp) => {
                let st = resp.status().as_u16();
                let val: Value = resp.json().await.unwrap_or_else(|_| json!({}));
                if st == 429 {
                    let retry_ms = val
                        .get("retryAfterMs")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(10_500);
                    self.pacer
                        .note_cooldown(Duration::from_millis(retry_ms + 350));
                    return SubmitOutcome::rate_limit(req.client_order_id, "arcus_429");
                }
                if st == 200 || st == 202 {
                    let oid = val
                        .get("orderId")
                        .or_else(|| val.get("id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(&req.client_order_id)
                        .to_string();
                    SubmitOutcome::ok(oid, req.client_order_id)
                } else {
                    let msg = val.to_string();
                    if msg.to_ascii_lowercase().contains("post")
                        || msg.to_ascii_lowercase().contains("cross")
                    {
                        SubmitOutcome::post_only_cross(req.client_order_id)
                    } else {
                        SubmitOutcome::err(req.client_order_id, format!("arcus HTTP {st}: {msg}"))
                    }
                }
            }
            Err(e) => SubmitOutcome::err(req.client_order_id, e.to_string()),
        }
    }

    async fn cancel_order(
        &self,
        symbol: &str,
        order_id: &str,
        client_order_id: Option<&str>,
    ) -> Result<()> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("arcus signer not configured"))?;
        let spec = self.get_spec(symbol)?;
        self.pacer.acquire().await;
        let ts_ns = self.next_ts_ns();
        let headers = signer.headers_typed(
            2,
            spec.market_id,
            ts_ns,
            0,
            None,
            None,
            None,
            None,
            None,
            client_order_id,
            Some(order_id),
        );
        let body = json!({
            "address": signer.address,
            "accountIndex": signer.account_index,
            "marketId": spec.market_id,
            "orderId": order_id,
        });
        let mut rb = self
            .http
            .post(format!("{ARCUS_REST_URL}/v1/cancelOrder"))
            .json(&body);
        for (k, v) in headers {
            rb = rb.header(k, v);
        }
        let resp = rb.send().await?;
        let st = resp.status().as_u16();
        if st != 200 && st != 202 && st != 404 {
            let txt = resp.text().await.unwrap_or_default();
            return Err(anyhow!("arcus cancel HTTP {st}: {txt}"));
        }
        Ok(())
    }

    async fn cancel_all(&self, symbol: Option<&str>) -> Result<()> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("arcus signer not configured"))?;
        let ts_ns = self.next_ts_ns();
        let mut body_map: BTreeMap<&'static str, Value> = BTreeMap::new();
        body_map.insert("accountIndex", json!(signer.account_index));
        body_map.insert("address", json!(signer.address));
        if let Some(sym) = symbol {
            let spec = self.get_spec(sym)?;
            body_map.insert("marketId", json!(spec.market_id));
        }
        let headers = signer.headers_legacy("cancelAllOrders", &body_map, ts_ns);
        let body_str = ArcusSigner::canonical_json(&body_map);
        let mut rb = self
            .http
            .post(format!("{ARCUS_REST_URL}/v1/cancelAllOrders"))
            .header("Content-Type", "application/json")
            .body(body_str);
        for (k, v) in headers {
            rb = rb.header(k, v);
        }
        let resp = rb.send().await?;
        let st = resp.status().as_u16();
        if st != 200 && st != 202 {
            let txt = resp.text().await.unwrap_or_default();
            return Err(anyhow!("arcus cancelAll HTTP {st}: {txt}"));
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
            match tokio_tungstenite::connect_async(ARCUS_WS_URL).await {
                Ok((ws, _)) => {
                    backoff = Duration::from_secs(1);
                    let (mut write, mut read) = ws.split();
                    for sym in &symbols {
                        if let Ok(spec) = self.get_spec(sym) {
                            let sub = json!({"type": "subscribe", "channel": "orderbook", "marketId": spec.market_id});
                            let _ = write.send(Message::Text(sub.to_string().into())).await;
                        }
                    }
                    if let Some(signer) = self.signer.as_ref() {
                        for ch in ["userFills", "orders"] {
                            let sub = json!({
                                "type": "subscribe",
                                "channel": ch,
                                "address": signer.address,
                                "accountIndex": signer.account_index,
                            });
                            let _ = write.send(Message::Text(sub.to_string().into())).await;
                        }
                    }
                    self.stream_ok.store(true, Ordering::Relaxed);
                    let _ = tx.send(VenueEvent::StreamUp(VenueId::Arcus)).await;
                    info!("[arcus] WS connected ({} symbols)", symbols.len());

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
                            venue: VenueId::Arcus,
                            reason: "ws_disconnected".into(),
                        })
                        .await;
                }
                Err(e) => warn!("[arcus] WS connect error: {e}; retrying in {:?}", backoff),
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

impl ArcusVenue {
    async fn handle_ws_msg(&self, val: &Value, tx: &mpsc::Sender<VenueEvent>) {
        let ch = val.get("channel").and_then(|v| v.as_str()).unwrap_or("");
        match ch {
            "orderbook" => {
                let mid = val
                    .get("marketId")
                    .or_else(|| val.get("data").and_then(|d| d.get("marketId")))
                    .and_then(|v| v.as_i64());
                let Some(sym) = mid.and_then(|id| self.market_id_to_sym.read().get(&id).cloned())
                else {
                    return;
                };
                let d = val.get("data").unwrap_or(val);
                let bid = d
                    .get("bids")
                    .and_then(|v| v.as_array())
                    .and_then(|a| a.first())
                    .map(|l| {
                        l.as_array()
                            .and_then(|p| p.first())
                            .map(|v| j_f64(Some(v)))
                            .unwrap_or_else(|| j_f64(l.get("price")))
                    })
                    .unwrap_or(0.0);
                let ask = d
                    .get("asks")
                    .and_then(|v| v.as_array())
                    .and_then(|a| a.first())
                    .map(|l| {
                        l.as_array()
                            .and_then(|p| p.first())
                            .map(|v| j_f64(Some(v)))
                            .unwrap_or_else(|| j_f64(l.get("price")))
                    })
                    .unwrap_or(0.0);
                if bid > 0.0 && ask > 0.0 {
                    let bbo = MarketBbo {
                        bid,
                        ask,
                        mark: (bid + ask) * 0.5,
                        ts_ms: now_ms(),
                    };
                    self.bbos.write().insert((VenueId::Arcus, sym.clone()), bbo);
                    let _ = tx.try_send(VenueEvent::BboUpdated {
                        venue: VenueId::Arcus,
                        symbol: sym,
                        bbo,
                    });
                }
            }
            "userFills" => {
                let fills = val
                    .get("fills")
                    .or_else(|| val.get("data").and_then(|d| d.get("fills")))
                    .or_else(|| val.get("data"))
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                for f in fills {
                    let fid = f
                        .get("fillId")
                        .or_else(|| f.get("tradeId"))
                        .or_else(|| f.get("id"))
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let oid = f
                        .get("orderId")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    if fid.is_empty() || !self.deduper.lock().insert_if_new(format!("arcus:{fid}")) {
                        continue;
                    }
                    let sym = f
                        .get("marketDisplayName")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                        .or_else(|| {
                            let id = f.get("marketId").and_then(|v| v.as_i64())?;
                            self.market_id_to_sym.read().get(&id).cloned()
                        })
                        .unwrap_or_default();
                    let qty = j_f64(f.get("size").or_else(|| f.get("qty"))).abs();
                    let px = j_f64(f.get("price"));
                    let side = if f
                        .get("side")
                        .and_then(|v| v.as_str())
                        .map(|s| s.eq_ignore_ascii_case("SELL"))
                        .unwrap_or(false)
                    {
                        Side::Sell
                    } else {
                        Side::Buy
                    };
                    if sym.is_empty() || qty <= 0.0 || px <= 0.0 {
                        continue;
                    }
                    let _ = tx
                        .send(VenueEvent::Fill(FillEvent {
                            venue: VenueId::Arcus,
                            symbol: sym,
                            fill_id: fid,
                            order_id: oid,
                            client_order_id: f
                                .get("clientId")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            side,
                            price: px,
                            qty,
                            fee_usd: j_f64(f.get("fee")),
                            is_maker: !f.get("isTaker").and_then(|v| v.as_bool()).unwrap_or(false),
                            ts_ms: now_ms(),
                        }))
                        .await;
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
    fn test_arcus_ed25519_typed_headers() {
        let sk = [0x22u8; 32];
        let signing = SigningKey::from_bytes(&sk);
        let pub_hex = hex::encode(signing.verifying_key().to_bytes());
        let signer = ArcusSigner::from_creds(
            "0x1111111111111111111111111111111111111111",
            &pub_hex,
            &hex::encode(sk),
            0,
        )
        .unwrap();
        let hdrs = signer.headers_typed(
            1,
            5,
            1794000000000000001,
            1794600000000000001,
            Some(0),
            Some(7500),
            Some(100),
            Some(false),
            Some(3),
            Some("gd_test_L1_1"),
            None,
        );
        assert_eq!(hdrs[0].1, pub_hex);
        assert_eq!(hdrs[2].1.len(), 128); // 64-byte Ed25519 sig hex
    }
}
