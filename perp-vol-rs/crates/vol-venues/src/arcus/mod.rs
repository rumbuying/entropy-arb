use crate::traits::{
    FillDeduper, PacerStats, PlaceLimitReq, SharedBbos, SharedSpecs, SlidingPacer, SubmitOutcome,
    VenueEvent, VolVenue,
};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use ed25519_dalek::{Signer as _, SigningKey};
use futures_util::{SinkExt, StreamExt};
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
use vol_core::{
    canonical_symbol, decimals_for_step, floor_to_step, format_decimal_fixed, now_ms, now_ns,
    round_price, AccountSnapshot, ExchangeOrder, FillEvent, InstrumentSpec, MarketBbo, OrderPolicy,
    PositionSnapshot, Side, VenueId,
};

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
}

pub struct ArcusVenue {
    http: Client,
    signer: Option<Arc<ArcusSigner>>,
    specs: SharedSpecs,
    bbos: SharedBbos,
    /// market_id -> canonical symbol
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
        max_reqs_per_10s: usize,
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
            .user_agent("perp-vol-rs/0.1")
            .build()?;

        let cap = max_reqs_per_10s.clamp(2, 20);
        let spacing_ms = (10_000 / cap as u64).clamp(250, 1500);

        Ok(Self {
            http,
            signer,
            specs,
            bbos,
            market_id_to_sym: Arc::new(RwLock::new(HashMap::new())),
            last_ts_ns: AtomicI64::new(0),
            pacer: SlidingPacer::new(
                cap,
                Duration::from_secs(10),
                Duration::from_millis(spacing_ms),
            ),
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

    fn good_til_us() -> i64 {
        (now_ns() / 1_000) + 35 * 24 * 3600 * 1_000_000
    }

    fn build_place_payload(
        signer: &ArcusSigner,
        spec: &InstrumentSpec,
        req: &PlaceLimitReq,
        ts_ns: i64,
        gtd_us: i64,
    ) -> Result<(Value, [(String, String); 3])> {
        let passive = matches!(req.policy, OrderPolicy::PostOnly);
        let px = round_price(spec, req.price, req.side, passive);
        let qty = floor_to_step(req.qty, spec.qty_step);
        let px_ticks = (px / spec.tick_size).round() as i64;
        let qty_q = (qty / spec.qty_step).round() as i64;
        if px_ticks <= 0 || qty_q <= 0 {
            return Err(anyhow!(
                "arcus quantized px_ticks={px_ticks} or qty_q={qty_q} <= 0"
            ));
        }
        let side_i = if req.side == Side::Buy { 0 } else { 1 };
        let (order_type, tif_str, tif_enum, include_cloid) = match req.policy {
            OrderPolicy::PostOnly => ("LIMIT", "ALO", 3, true),
            OrderPolicy::Gtc => ("LIMIT", "GTT", 0, true),
            OrderPolicy::Ioc => ("MARKET", "IOC", 2, false),
        };
        let signed_cloid = if include_cloid && !req.client_order_id.is_empty() {
            Some(req.client_order_id.as_str())
        } else {
            None
        };
        let headers = signer.headers_typed(
            1,
            spec.market_id,
            ts_ns,
            gtd_us * 1_000,
            Some(side_i),
            Some(px_ticks),
            Some(qty_q),
            Some(req.reduce_only),
            Some(tif_enum),
            signed_cloid,
            None,
        );
        let mut body = json!({
            "address": signer.address,
            "marketId": spec.market_id,
            "accountIndex": signer.account_index,
            "orderSide": if req.side == Side::Buy { "BUY" } else { "SELL" },
            "orderType": order_type,
            "timeInForce": tif_str,
            "quantity": format_decimal_fixed(qty, spec.size_decimals),
            "price": format_decimal_fixed(px, spec.price_decimals),
            "goodTilTime": gtd_us.to_string(),
            "timestamp": ts_ns,
        });
        if let Some(cid) = signed_cloid {
            body["clientId"] = json!(cid);
        }
        if req.reduce_only {
            body["reduceOnly"] = json!(true);
        }
        Ok((body, headers))
    }

    fn build_cancel_payload(
        signer: &ArcusSigner,
        spec: &InstrumentSpec,
        order_id: &str,
        ts_ns: i64,
    ) -> (Value, [(String, String); 3]) {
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
            None,
            Some(order_id),
        );
        let body = json!({
            "kind": "orderId",
            "orderId": order_id,
            "address": signer.address,
            "marketId": spec.market_id,
            "accountIndex": signer.account_index,
            "timestamp": ts_ns,
        });
        (body, headers)
    }

    fn get_spec(&self, sym: &str) -> Result<InstrumentSpec> {
        let c = canonical_symbol(sym);
        self.specs
            .read()
            .get(&(VenueId::Arcus, c.clone()))
            .cloned()
            .ok_or_else(|| anyhow!("Arcus spec not loaded: {c}"))
    }
}

fn j_f64(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn parse_arcus_fee_bps(row: &Value, ppm_keys: &[&str], rate_keys: &[&str]) -> f64 {
    for k in ppm_keys {
        if let Some(v) = row.get(*k) {
            let ppm = j_f64(Some(v));
            if ppm.abs() > 0.0 || v.is_number() || v.is_string() {
                return ppm / 100.0;
            }
        }
    }
    for k in rate_keys {
        if let Some(v) = row.get(*k) {
            let rate = j_f64(Some(v));
            if rate.abs() > 0.0 {
                return rate * 1e4;
            }
        }
    }
    0.0
}

#[async_trait]
impl VolVenue for ArcusVenue {
    fn venue_id(&self) -> VenueId {
        VenueId::Arcus
    }

    fn has_credentials(&self) -> bool {
        self.signer.is_some()
    }

    fn is_stream_healthy(&self) -> bool {
        self.stream_ok.load(Ordering::Relaxed)
    }

    fn pacer_stats(&self) -> PacerStats {
        self.pacer.stats()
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
            let Some(native) = row.get("marketDisplayName").and_then(|v| v.as_str()) else {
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
                (1.0 / imf).floor().clamp(1.0, 50.0)
            } else {
                10.0
            };
            let maker_bps = parse_arcus_fee_bps(
                &row,
                &["effectiveMakerFeePpm", "baseMakerFeePpm"],
                &["makerFeeRate", "makerFee"],
            );
            let taker_bps = parse_arcus_fee_bps(
                &row,
                &["effectiveTakerFeePpm", "baseTakerFeePpm"],
                &["takerFeeRate", "takerFee"],
            );
            let canon = canonical_symbol(native);
            let spec = InstrumentSpec {
                venue: VenueId::Arcus,
                symbol: canon.clone(),
                venue_symbol: native.to_string(),
                market_id: mid,
                tick_size: tick,
                qty_step: step,
                price_decimals: decimals_for_step(tick),
                size_decimals: decimals_for_step(step),
                min_qty,
                min_notional,
                max_leverage: max_lev,
                maker_fee_bps: maker_bps,
                taker_fee_bps: taker_bps,
            };
            s_guard.insert((VenueId::Arcus, canon.clone()), spec.clone());
            m_guard.insert(mid, canon.clone());
            specs_out.push(spec);

            let mark = j_f64(
                row.get("markPx")
                    .or_else(|| row.get("markPrice"))
                    .or_else(|| row.get("oraclePrice")),
            );
            let bid = j_f64(row.get("bestBid"));
            let ask = j_f64(row.get("bestAsk"));
            let funding = j_f64(row.get("nextFundingRate").or_else(|| row.get("fundingRate")));
            if mark > 0.0 || (bid > 0.0 && ask > 0.0) {
                b_guard.insert(
                    (VenueId::Arcus, canon),
                    MarketBbo {
                        bid: if bid > 0.0 { bid } else { mark },
                        ask: if ask > 0.0 { ask } else { mark },
                        bid_size: 0.0,
                        ask_size: 0.0,
                        mark: if mark > 0.0 { mark } else { (bid + ask) * 0.5 },
                        funding_rate_hourly: funding,
                        ts_ms: ts,
                    },
                );
            }
        }
        Ok(specs_out)
    }

    async fn fetch_bbo(&self, sym: &str) -> Result<MarketBbo> {
        let canon = canonical_symbol(sym);
        if let Some(cached) = self.bbos.read().get(&(VenueId::Arcus, canon.clone())) {
            if now_ms() - cached.ts_ms < 2_500 && cached.is_valid() {
                return Ok(*cached);
            }
        }
        let _ = self.load_markets().await?;
        self.bbos
            .read()
            .get(&(VenueId::Arcus, canon.clone()))
            .copied()
            .ok_or_else(|| anyhow!("Arcus BBO missing for {canon}"))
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
        let mut positions = Vec::new();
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
                .map(canonical_symbol)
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
            positions.push(PositionSnapshot {
                venue: VenueId::Arcus,
                symbol: sym,
                qty,
                entry_price: j_f64(p.get("entryPrice")),
                mark_price: j_f64(p.get("markPrice").or_else(|| p.get("entryPrice"))),
                unrealized_pnl: j_f64(p.get("unrealizedPnl")),
                liq_price: p
                    .get("liquidationPrice")
                    .map(|v| j_f64(Some(v)))
                    .filter(|&x| x > 0.0),
                leverage: 10.0,
            });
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

    async fn fetch_open_orders(&self, sym_filter: Option<&str>) -> Result<Vec<ExchangeOrder>> {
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
        let target_canon = sym_filter.map(canonical_symbol);
        let mut out = Vec::new();
        for o in arr {
            let sym = o
                .get("marketDisplayName")
                .or_else(|| o.get("market"))
                .and_then(|v| v.as_str())
                .map(canonical_symbol)
                .or_else(|| {
                    let mid = o.get("marketId").and_then(|v| v.as_i64())?;
                    self.market_id_to_sym.read().get(&mid).cloned()
                })
                .unwrap_or_default();
            if let Some(ref target) = target_canon {
                if &sym != target {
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

        for attempt in 0..2 {
            self.pacer.acquire().await;
            let ts_ns = self.next_ts_ns();
            let gtd_us = Self::good_til_us();
            let (body, headers) = match Self::build_place_payload(signer, &spec, &req, ts_ns, gtd_us)
            {
                Ok(p) => p,
                Err(e) => return SubmitOutcome::err(req.client_order_id, e.to_string()),
            };
            let body_str = serde_json::to_string(&body).unwrap_or_else(|_| "{}".into());
            let mut rb = self
                .http
                .post(format!("{ARCUS_REST_URL}/v1/placeOrder"))
                .query(&[("address", signer.address.as_str())])
                .header("Content-Type", "application/json")
                .body(body_str);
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
                    if st == 401 && attempt == 0 {
                        let msg = val.to_string().to_ascii_lowercase();
                        if msg.contains("timestamp") {
                            tokio::time::sleep(Duration::from_millis(3)).await;
                            continue;
                        }
                    }
                    if st == 200 || st == 202 {
                        let st_str = val.get("status").and_then(|v| v.as_str()).unwrap_or("");
                        let rej = val
                            .get("rejectionReason")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if st_str.eq_ignore_ascii_case("REJECTED") {
                            let low = rej.to_ascii_lowercase();
                            if low.contains("post_only")
                                || low.contains("would_cross")
                                || low.contains("cross")
                            {
                                return SubmitOutcome::post_only_cross(req.client_order_id);
                            }
                            return SubmitOutcome::err(
                                req.client_order_id,
                                format!("arcus REJECTED: {rej}"),
                            );
                        }
                        let oid = val
                            .get("orderId")
                            .or_else(|| val.get("id"))
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string())
                            .filter(|s| !s.is_empty());
                        return match oid {
                            Some(id) => SubmitOutcome::ok(id, req.client_order_id),
                            None => SubmitOutcome::err(
                                req.client_order_id,
                                format!("arcus ACK missing orderId: {val}"),
                            ),
                        };
                    }
                    let msg = val.to_string();
                    let low = msg.to_ascii_lowercase();
                    if low.contains("post_only")
                        || low.contains("would_cross")
                        || low.contains("would cross")
                    {
                        return SubmitOutcome::post_only_cross(req.client_order_id);
                    }
                    return SubmitOutcome::err(
                        req.client_order_id,
                        format!("arcus HTTP {st}: {msg}"),
                    );
                }
                Err(e) => return SubmitOutcome::err(req.client_order_id, e.to_string()),
            }
        }
        SubmitOutcome::err(req.client_order_id, "arcus timestamp retry exhausted")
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
            .ok_or_else(|| anyhow!("arcus signer not configured"))?;
        let spec = self.get_spec(sym)?;
        for attempt in 0..2 {
            self.pacer.acquire().await;
            let ts_ns = self.next_ts_ns();
            let (body, headers) = Self::build_cancel_payload(signer, &spec, order_id, ts_ns);
            let body_str = serde_json::to_string(&body).unwrap_or_else(|_| "{}".into());
            let mut rb = self
                .http
                .post(format!("{ARCUS_REST_URL}/v1/cancelOrder"))
                .query(&[("address", signer.address.as_str())])
                .header("Content-Type", "application/json")
                .body(body_str);
            for (k, v) in headers {
                rb = rb.header(k, v);
            }
            let resp = rb.send().await?;
            let st = resp.status().as_u16();
            if st == 401 && attempt == 0 {
                let txt = resp.text().await.unwrap_or_default();
                if txt.to_ascii_lowercase().contains("timestamp") {
                    tokio::time::sleep(Duration::from_millis(3)).await;
                    continue;
                }
                return Err(anyhow!("arcus cancel HTTP 401: {txt}"));
            }
            if st != 200 && st != 202 && st != 404 {
                let txt = resp.text().await.unwrap_or_default();
                return Err(anyhow!("arcus cancel HTTP {st}: {txt}"));
            }
            return Ok(());
        }
        Ok(())
    }

    fn supports_order_fill_lookup(&self) -> bool {
        true
    }

    async fn fetch_order_terminal_summary(
        &self,
        canonical_sym: &str,
        order_id: &str,
        _client_order_id: Option<&str>,
    ) -> Result<Option<crate::traits::OrderTerminalSummary>> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("arcus signer not configured"))?;
        self.pacer.acquire().await;
        let resp = self
            .http
            .get(format!("{ARCUS_REST_URL}/v1/order/{order_id}"))
            .query(&[
                ("address", signer.address.as_str()),
                ("accountIndex", &signer.account_index.to_string()),
            ])
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(anyhow!(
                "arcus /v1/order/{order_id} HTTP {}",
                resp.status()
            ));
        }
        let body: Value = resp.json().await?;
        let spec_opt = self
            .specs
            .read()
            .get(&(VenueId::Arcus, canonical_symbol(canonical_sym)))
            .cloned();
        let summary = Self::parse_order_terminal_summary(&body, spec_opt.as_ref())?;
        Ok(Some(summary))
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
            match tokio_tungstenite::connect_async(ARCUS_WS_URL).await {
                Ok((ws, _)) => {
                    backoff = Duration::from_secs(1);
                    let (mut write, mut read) = ws.split();
                    let mut books: HashMap<String, (BTreeMap<i64, f64>, BTreeMap<i64, f64>, f64)> =
                        HashMap::new();
                    for sym in &canonical_symbols {
                        if let Ok(spec) = self.get_spec(sym) {
                            let sub = json!({
                                "type": "subscribe",
                                "channel": "l2OrderbookUpdates",
                                "id": spec.venue_symbol,
                                "nLevels": 20
                            });
                            let _ = write.send(Message::Text(sub.to_string().into())).await;
                            if let Some(signer) = self.signer.as_ref() {
                                for ch in ["orders", "userFills"] {
                                    let psub = json!({
                                        "type": "subscribe",
                                        "channel": ch,
                                        "id": signer.address,
                                        "accountIndex": signer.account_index,
                                        "market": spec.venue_symbol,
                                    });
                                    let _ = write.send(Message::Text(psub.to_string().into())).await;
                                }
                            }
                        }
                    }
                    self.stream_ok.store(true, Ordering::Relaxed);
                    let _ = tx.send(VenueEvent::StreamUp(VenueId::Arcus)).await;
                    info!("[arcus] WS connected ({} symbols)", canonical_symbols.len());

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
                                            self.handle_ws_msg(&val, &mut books, &tx).await;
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
    async fn handle_ws_msg(
        &self,
        val: &Value,
        books: &mut HashMap<String, (BTreeMap<i64, f64>, BTreeMap<i64, f64>, f64)>,
        tx: &mpsc::Sender<VenueEvent>,
    ) {
        let msg_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let ch = val.get("channel").and_then(|v| v.as_str()).unwrap_or("");
        match ch {
            "l2OrderbookUpdates" => {
                if msg_type != "subscribed" && msg_type != "channel_data" {
                    return;
                }
                let Some(mname) = val.get("id").and_then(|v| v.as_str()) else {
                    return;
                };
                let sym = canonical_symbol(mname);
                let tick = self
                    .specs
                    .read()
                    .get(&(VenueId::Arcus, sym.clone()))
                    .map(|s| s.tick_size)
                    .unwrap_or(0.01);
                let Some(contents) = val.get("contents") else {
                    return;
                };
                let entry = books
                    .entry(sym.clone())
                    .or_insert_with(|| (BTreeMap::new(), BTreeMap::new(), tick));
                if msg_type == "subscribed" {
                    entry.0.clear();
                    entry.1.clear();
                }
                let apply_side = |map: &mut BTreeMap<i64, f64>, key: &str| {
                    if let Some(arr) = contents.get(key).and_then(|v| v.as_array()) {
                        for pair in arr {
                            if let Some(a) = pair.as_array() {
                                let px = j_f64(a.first());
                                let sz = j_f64(a.get(1));
                                if px > 0.0 {
                                    let k = (px / tick).round() as i64;
                                    if sz <= 1e-12 {
                                        map.remove(&k);
                                    } else {
                                        map.insert(k, sz);
                                    }
                                }
                            }
                        }
                    }
                };
                apply_side(&mut entry.0, "bids");
                apply_side(&mut entry.1, "asks");
                if let (Some((&b_tick, &b_sz)), Some((&a_tick, &a_sz))) =
                    (entry.0.iter().next_back(), entry.1.iter().next())
                {
                    let bid = b_tick as f64 * tick;
                    let ask = a_tick as f64 * tick;
                    if bid > 0.0 && ask >= bid {
                        let prev_funding = self
                            .bbos
                            .read()
                            .get(&(VenueId::Arcus, sym.clone()))
                            .map(|b| b.funding_rate_hourly)
                            .unwrap_or(0.0);
                        let bbo = MarketBbo {
                            bid,
                            ask,
                            bid_size: b_sz,
                            ask_size: a_sz,
                            mark: (bid + ask) * 0.5,
                            funding_rate_hourly: prev_funding,
                            ts_ms: now_ms(),
                        };
                        self.bbos
                            .write()
                            .insert((VenueId::Arcus, sym.clone()), bbo);
                        let _ = tx.try_send(VenueEvent::BboUpdated {
                            venue: VenueId::Arcus,
                            symbol: sym,
                            bbo,
                        });
                    }
                }
            }
            "userFills" => {
                let contents = val.get("contents").unwrap_or(val);
                if msg_type == "subscribed"
                    || contents
                        .get("isSnapshot")
                        .and_then(|x| x.as_bool())
                        .unwrap_or(false)
                {
                    return;
                }
                let top_market = val.get("market").and_then(|v| v.as_str()).unwrap_or("");
                let fills = contents
                    .get("fills")
                    .or_else(|| val.get("fills"))
                    .or_else(|| val.get("data").and_then(|d| d.get("fills")))
                    .or_else(|| contents.as_array().map(|_| contents))
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                for f in fills {
                    let fid = f
                        .get("fillId")
                        .or_else(|| f.get("tradeId"))
                        .or_else(|| f.get("id"))
                        .and_then(|v| {
                            v.as_str()
                                .map(|s| s.to_string())
                                .or_else(|| if v.is_number() { Some(v.to_string()) } else { None })
                        })
                        .unwrap_or_default();
                    let oid = f
                        .get("orderId")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    if fid.is_empty()
                        || !self
                            .deduper
                            .lock()
                            .insert_if_new(format!("arcus:{oid}:{fid}"))
                    {
                        continue;
                    }
                    let sym = f
                        .get("marketDisplayName")
                        .or_else(|| f.get("market"))
                        .and_then(|v| v.as_str())
                        .map(canonical_symbol)
                        .or_else(|| {
                            if !top_market.is_empty() {
                                Some(canonical_symbol(top_market))
                            } else {
                                let id = f.get("marketId").and_then(|v| v.as_i64())?;
                                self.market_id_to_sym.read().get(&id).cloned()
                            }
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
                    let is_maker = f
                        .get("role")
                        .or_else(|| f.get("liquidity"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.eq_ignore_ascii_case("MAKER"))
                        .unwrap_or_else(|| {
                            !f.get("isTaker").and_then(|v| v.as_bool()).unwrap_or(false)
                        });
                    let _ = tx
                        .send(VenueEvent::Fill(FillEvent {
                            venue: VenueId::Arcus,
                            symbol: sym,
                            trade_id: fid,
                            order_id: oid,
                            client_order_id: f
                                .get("clientId")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string()),
                            side,
                            price: px,
                            qty,
                            fee_usd: j_f64(f.get("fee")),
                            is_maker,
                            ts_ms: now_ms(),
                        }))
                        .await;
                }
            }
            "orders" => {
                if msg_type == "subscribed" {
                    return;
                }
                let d = val.get("contents").or_else(|| val.get("data")).unwrap_or(val);
                let top_market = val.get("market").and_then(|v| v.as_str()).unwrap_or("");
                let items: Vec<Value> = if let Some(arr) = d.get("orders").and_then(|v| v.as_array()) {
                    arr.clone()
                } else {
                    vec![d.clone()]
                };
                for item in items {
                    let status = item.get("status").and_then(|v| v.as_str()).unwrap_or("");
                    let cancel_reason = item
                        .get("cancelReason")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if status.eq_ignore_ascii_case("CANCELED")
                        && cancel_reason.eq_ignore_ascii_case("MODIFY_CANCELED")
                    {
                        continue;
                    }
                    if matches!(
                        status.to_ascii_uppercase().as_str(),
                        "FILLED" | "CANCELED" | "CANCELLED" | "EXPIRED" | "REJECTED"
                    ) {
                        let oid = item
                            .get("orderId")
                            .or_else(|| item.get("id"))
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string();
                        let sym = item
                            .get("marketDisplayName")
                            .or_else(|| item.get("market"))
                            .and_then(|v| v.as_str())
                            .map(canonical_symbol)
                            .or_else(|| {
                                if !top_market.is_empty() {
                                    Some(canonical_symbol(top_market))
                                } else {
                                    let id = item.get("marketId").and_then(|v| v.as_i64())?;
                                    self.market_id_to_sym.read().get(&id).cloned()
                                }
                            })
                            .unwrap_or_default();
                        if !oid.is_empty() && !sym.is_empty() {
                            let filled_qty = item
                                .get("filledSize")
                                .or_else(|| item.get("filled"))
                                .map(|v| j_f64(Some(v)).abs())
                                .or_else(|| {
                                    let orig = item.get("originalSize").map(|v| j_f64(Some(v)).abs())?;
                                    let rem = item.get("remainingSize").map(|v| j_f64(Some(v)).abs())?;
                                    Some((orig - rem).max(0.0))
                                });
                            let _ = tx
                                .send(VenueEvent::OrderClosed {
                                    venue: VenueId::Arcus,
                                    symbol: sym,
                                    order_id: oid,
                                    client_order_id: item
                                        .get("clientId")
                                        .and_then(|v| v.as_str())
                                        .map(|s| s.to_string()),
                                    status: status.to_string(),
                                    filled_qty,
                                })
                                .await;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    pub(crate) fn parse_order_terminal_summary(
        body: &Value,
        spec: Option<&InstrumentSpec>,
    ) -> Result<crate::traits::OrderTerminalSummary> {
        let order = body.get("order").unwrap_or(body);
        if !order.is_object() {
            return Err(anyhow!("arcus /v1/order payload is not an object"));
        }
        let st_s = order
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_uppercase();
        let terminal = matches!(
            st_s.as_str(),
            "FILLED" | "CANCELED" | "CANCELLED" | "EXPIRED" | "REJECTED"
        );
        let cum_filled_qty = if let Some(v) = order.get("filledSize").or_else(|| order.get("filled"))
        {
            j_f64(Some(v)).abs()
        } else if order.get("originalSize").is_some() && order.get("remainingSize").is_some() {
            let orig = j_f64(order.get("originalSize")).abs();
            let rem = j_f64(order.get("remainingSize")).abs();
            (orig - rem).max(0.0)
        } else {
            return Err(anyhow!(
                "arcus /v1/order missing filledSize and originalSize/remainingSize"
            ));
        };
        let avg_px = j_f64(
            order
                .get("avgFillPrice")
                .or_else(|| order.get("averagePrice"))
                .or_else(|| order.get("price")),
        );
        let tif = order
            .get("timeInForce")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let otype = order
            .get("orderType")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let is_maker =
            !tif.eq_ignore_ascii_case("IOC") && !otype.eq_ignore_ascii_case("MARKET");
        let fee_usd = if let Some(v) = order.get("fee") {
            j_f64(Some(v))
        } else if let Some(sp) = spec {
            let bps = if is_maker {
                sp.maker_fee_bps
            } else {
                sp.taker_fee_bps
            };
            cum_filled_qty * avg_px * (bps / 10_000.0)
        } else {
            0.0
        };
        let ts_ms = order
            .get("updatedAt")
            .or_else(|| order.get("timestamp"))
            .and_then(|v| v.as_i64())
            .unwrap_or_else(now_ms);
        Ok(crate::traits::OrderTerminalSummary {
            terminal,
            cum_filled_qty,
            avg_px,
            fee_usd,
            is_maker,
            ts_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_signer() -> ArcusSigner {
        let sk_hex = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20";
        let seed: [u8; 32] = hex::decode(sk_hex).unwrap().try_into().unwrap();
        let pub_hex = hex::encode(SigningKey::from_bytes(&seed).verifying_key().to_bytes());
        ArcusSigner::from_creds("0xabc", &pub_hex, sk_hex, 0).unwrap()
    }

    fn test_spec() -> InstrumentSpec {
        InstrumentSpec {
            venue: VenueId::Arcus,
            symbol: "SOL".into(),
            venue_symbol: "SOL-USD".into(),
            market_id: 3,
            tick_size: 0.01,
            qty_step: 0.01,
            price_decimals: 2,
            size_decimals: 2,
            min_qty: 0.01,
            min_notional: 5.0,
            max_leverage: 20.0,
            maker_fee_bps: 1.5,
            taker_fee_bps: 4.5,
        }
    }

    #[test]
    fn arcus_place_payload_matches_v1_place_order_schema() {
        let signer = test_signer();
        let spec = test_spec();
        let req_alo = PlaceLimitReq {
            symbol: "SOL".into(),
            side: Side::Sell,
            price: 55.004,
            qty: 4.199,
            policy: OrderPolicy::PostOnly,
            reduce_only: false,
            client_order_id: "vol_test_1".into(),
        };
        let (body, hdrs) =
            ArcusVenue::build_place_payload(&signer, &spec, &req_alo, 1_700_000_000_000_000_000, 1_800_000_000_000_000)
                .unwrap();
        assert_eq!(body["orderSide"], "SELL");
        assert_eq!(body["orderType"], "LIMIT");
        assert_eq!(body["timeInForce"], "ALO");
        assert_eq!(body["price"], "55.01"); // passive sell rounds up
        assert_eq!(body["quantity"], "4.19"); // qty floors
        assert_eq!(body["goodTilTime"], "1800000000000000");
        assert_eq!(body["clientId"], "vol_test_1");
        assert!(body.get("reduceOnly").is_none());
        assert_eq!(hdrs[0].0, "X-API-Key");

        let req_ioc = PlaceLimitReq {
            symbol: "SOL".into(),
            side: Side::Buy,
            price: 55.123,
            qty: 4.199,
            policy: OrderPolicy::Ioc,
            reduce_only: true,
            client_order_id: "vol_ioc_1".into(),
        };
        let (body_ioc, _) =
            ArcusVenue::build_place_payload(&signer, &spec, &req_ioc, 1_700_000_000_000_000_001, 1_800_000_000_000_000)
                .unwrap();
        assert_eq!(body_ioc["orderSide"], "BUY");
        assert_eq!(body_ioc["orderType"], "MARKET");
        assert_eq!(body_ioc["timeInForce"], "IOC");
        assert_eq!(body_ioc["reduceOnly"], true);
        assert!(body_ioc.get("clientId").is_none());
    }

    #[test]
    fn arcus_cancel_payload_has_kind_and_timestamp_and_omits_client_id() {
        let signer = test_signer();
        let spec = test_spec();
        let (body, hdrs) =
            ArcusVenue::build_cancel_payload(&signer, &spec, "ord-999", 1_700_000_000_000_000_005);
        assert_eq!(body["kind"], "orderId");
        assert_eq!(body["orderId"], "ord-999");
        assert_eq!(body["timestamp"], 1_700_000_000_000_000_005i64);
        assert_eq!(hdrs[1].1, "1700000000000000005");
    }

    #[test]
    fn arcus_terminal_order_summary_parser_handles_canceled_filled_and_open() {
        let sp = test_spec();
        let canceled = json!({
            "order": {
                "status": "CANCELED",
                "originalSize": "0.1",
                "remainingSize": "0.1",
                "price": "3000.0",
                "timeInForce": "ALO"
            }
        });
        let s0 = ArcusVenue::parse_order_terminal_summary(&canceled, Some(&sp)).unwrap();
        assert!(s0.terminal);
        assert!(s0.cum_filled_qty.abs() < 1e-9);

        let filled = json!({
            "order": {
                "status": "FILLED",
                "originalSize": "0.1",
                "remainingSize": "0.0",
                "avgFillPrice": "2999.5",
                "timeInForce": "ALO"
            }
        });
        let s1 = ArcusVenue::parse_order_terminal_summary(&filled, Some(&sp)).unwrap();
        assert!(s1.terminal);
        assert!((s1.cum_filled_qty - 0.1).abs() < 1e-9);
        assert!((s1.avg_px - 2999.5).abs() < 1e-9);
        assert!(s1.is_maker);

        let open = json!({
            "order": {
                "status": "OPEN",
                "originalSize": "0.1",
                "remainingSize": "0.1"
            }
        });
        let s2 = ArcusVenue::parse_order_terminal_summary(&open, Some(&sp)).unwrap();
        assert!(!s2.terminal);
    }
}
