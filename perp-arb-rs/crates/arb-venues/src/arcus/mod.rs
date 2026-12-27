use crate::traits::{
    ExchangeAdapter, FillDeduper, MakerOrderReq, MarketEvent, ModifyOrderReq, PrivateEvent,
    SharedBooks, SharedSpecs, SubmitOutcome, TakerOrderReq, TakerOutcome,
};
use anyhow::{anyhow, Result};
use arb_core::{
    now_ns, now_us, AccountSnapshot, FillEvent, FundingUpdate, InstrumentSpec, OrderBook,
    OrderStatus, OrderUpdateEvent, Side, VenueId, VenuePosition,
};
use async_trait::async_trait;
use ed25519_dalek::{Signer as _, SigningKey};
use futures_util::{SinkExt, StreamExt};
use parking_lot::{Mutex, RwLock};
use reqwest::Client;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};

pub const ARCUS_REST_URL: &str = "https://api.arcus.xyz";
pub const ARCUS_WS_URL: &str = "wss://api.arcus.xyz/v1/ws";
const DMS_ARM_US: i64 = 180 * 1_000_000;
const DMS_REFRESH_SEC: u64 = 60;
/// Proactive 10-second sliding-window order pacer for Arcus (`order` pool is ~30-35/10s).
/// Keeps steady-state modifies <= 18/10s and reserves 6/10s for fresh places, eliminating 429 freezes!
const ARCUS_ORDER_WINDOW_SEC: u64 = 10;
const ARCUS_ORDER_MAX_10S: usize = 24;
const ARCUS_MODIFY_MAX_10S: usize = 18;
const ARCUS_MIN_SPACING_MS: u64 = 200;
const ARCUS_DRIP_SPACING_MS: u64 = 10_500;
const ARCUS_DRIP_DURATION_SEC: u64 = 300;

struct ArcusPacer {
    window: VecDeque<Instant>,
    /// Timestamp of the most recently granted write slot (never pruned by the 10s window)
    last_grant: Option<Instant>,
    /// Exact server-mandated cooldown from HTTP 429 `retryAfterMs` (+350ms safety cushion)
    cooldown_until: Option<Instant>,
    /// When Arcus `account_empty` hits (1 write / 10s pool floor), pace smoothly at 1 write / 10.5s
    drip_until: Option<Instant>,
}

impl ArcusPacer {
    fn new() -> Self {
        Self {
            window: VecDeque::with_capacity(64),
            last_grant: None,
            cooldown_until: None,
            drip_until: None,
        }
    }
}

pub struct ArcusSigner {
    pub address: String,
    pub pub_hex: String,
    pub account_index: i64,
    signing_key: SigningKey,
}

impl ArcusSigner {
    pub fn from_creds(address: &str, api_key_hex: &str, secret_hex: &str, account_index: i64) -> Result<Self> {
        let addr = address.trim().to_lowercase();
        let pub_hex = api_key_hex
            .trim()
            .to_lowercase()
            .trim_start_matches("0x")
            .to_string();
        let sk_clean = secret_hex.trim().to_lowercase();
        let sk_bytes = hex::decode(sk_clean.trim_start_matches("0x"))
            .map_err(|e| anyhow!("invalid ARCUS_SECRET_KEY hex: {e}"))?;
        if sk_bytes.len() != 32 && sk_bytes.len() != 64 {
            return Err(anyhow!(
                "ARCUS_SECRET_KEY must be 32 or 64 bytes, got {}",
                sk_bytes.len()
            ));
        }
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&sk_bytes[..32]);
        let signing_key = SigningKey::from_bytes(&seed);
        let derived_pub = hex::encode(signing_key.verifying_key().to_bytes());
        if derived_pub != pub_hex {
            return Err(anyhow!(
                "Arcus API key mismatch: derived {} vs configured {}",
                derived_pub,
                pub_hex
            ));
        }
        Ok(Self {
            address: addr,
            pub_hex,
            account_index,
            signing_key,
        })
    }

    pub fn sign_hex(&self, msg: &[u8]) -> String {
        hex::encode(self.signing_key.sign(msg).to_bytes())
    }

    /// Canonical compact sorted JSON matching Python `json.dumps(body, sort_keys=True, separators=(",",":"))`.
    pub fn canonical_json(map: &BTreeMap<&'static str, Value>) -> String {
        let mut obj = Map::new();
        for (k, v) in map {
            obj.insert((*k).to_string(), v.clone());
        }
        serde_json::to_string(&Value::Object(obj)).unwrap_or_else(|_| "{}".into())
    }

    /// Scheme 1 typed headers (`op`: 1=place, 2=cancel, 3=modify; `tif`: 0=GTT, 1=FOK, 2=IOC, 3=ALO).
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
            p.insert("t", json!(tif_enum.unwrap_or(2)));
        }
        if (op == 2 || op == 3) && order_id.map(|s| !s.is_empty()).unwrap_or(false) {
            p.insert("id", json!(order_id.unwrap()));
        }
        let canon = Self::canonical_json(&p);
        let sig = self.sign_hex(canon.as_bytes());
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
        let msg = format!("{}{}{}", ts_ns, action, canon);
        let sig = self.sign_hex(msg.as_bytes());
        [
            ("X-API-Key".into(), self.pub_hex.clone()),
            ("X-Timestamp".into(), ts_ns.to_string()),
            ("X-Signature".into(), sig),
        ]
    }
}

pub struct ArcusAdapter {
    http: Client,
    signer: Option<Arc<ArcusSigner>>,
    books: SharedBooks,
    specs: SharedSpecs,
    market_to_sym: Arc<RwLock<HashMap<String, String>>>,
    sym_to_market: Arc<RwLock<HashMap<String, String>>>,
    public_ready: Arc<AtomicBool>,
    private_ready: Arc<AtomicBool>,
    dms_armed: Arc<AtomicBool>,
    /// Waiters for taker IOC terminal settlement from private `orders` WS (avoids 400ms REST polling!)
    taker_waiters: Arc<Mutex<HashMap<String, oneshot::Sender<OrderUpdateEvent>>>>,
    coi_seq: AtomicU64,
    /// Strictly monotonic request timestamp (ns) preventing 401 "request timestamp already used" under concurrent multi-pair load
    last_ts_ns: AtomicI64,
    /// Proactive 10-second sliding-window & adaptive 10.5s drip pacer for Arcus place/modify requests
    order_pacer: Mutex<ArcusPacer>,
    /// Whether native `/v1/modifyOrder` works; auto-falls back to cancel+place if 404/405
    modify_supported: Arc<AtomicBool>,
    /// Opt-in public `trades` WS subscription (used by `hl-mm` shadow fill simulator).
    subscribe_trades: bool,
}

impl ArcusAdapter {
    pub fn new(
        signer: Option<Arc<ArcusSigner>>,
        books: SharedBooks,
        specs: SharedSpecs,
    ) -> Self {
        let http = Client::builder()
            .pool_idle_timeout(Duration::from_secs(75))
            .tcp_keepalive(Duration::from_secs(20))
            .timeout(Duration::from_secs(8))
            .user_agent("perp-arb-rs/0.1")
            .build()
            .expect("reqwest client");
        Self {
            http,
            signer,
            books,
            specs,
            market_to_sym: Arc::new(RwLock::new(HashMap::new())),
            sym_to_market: Arc::new(RwLock::new(HashMap::new())),
            public_ready: Arc::new(AtomicBool::new(false)),
            private_ready: Arc::new(AtomicBool::new(false)),
            dms_armed: Arc::new(AtomicBool::new(false)),
            taker_waiters: Arc::new(Mutex::new(HashMap::new())),
            coi_seq: AtomicU64::new(1),
            last_ts_ns: AtomicI64::new(0),
            order_pacer: Mutex::new(ArcusPacer::new()),
            modify_supported: Arc::new(AtomicBool::new(true)),
            subscribe_trades: false,
        }
    }

    pub fn with_public_trades(mut self, enabled: bool) -> Self {
        self.subscribe_trades = enabled;
        self
    }

    fn record_rate_limit_at(&self, now: Instant, val: &Value) {
        let retry_ms = val
            .get("retryAfterMs")
            .and_then(|v| v.as_i64())
            .unwrap_or(10_000)
            .clamp(500, 30_000) as u64;
        let is_empty = val
            .get("reason")
            .and_then(|v| v.as_str())
            .map(|r| r == "account_empty")
            .unwrap_or(false)
            || retry_ms >= 5_000;
        let mut p = self.order_pacer.lock();
        let next_cd = now + Duration::from_millis(retry_ms + 350);
        p.cooldown_until = Some(match p.cooldown_until {
            Some(prev) if prev > next_cd => prev,
            _ => next_cd,
        });
        if is_empty {
            p.drip_until = Some(now + Duration::from_secs(ARCUS_DRIP_DURATION_SEC));
            p.window.clear();
            p.last_grant = None;
        }
    }

    fn acquire_order_slot_at(&self, now: Instant, is_modify: bool) -> bool {
        let mut p = self.order_pacer.lock();
        if let Some(cd) = p.cooldown_until {
            if now < cd {
                return false;
            }
            p.cooldown_until = None;
        }
        let win = Duration::from_secs(ARCUS_ORDER_WINDOW_SEC);
        while let Some(&front) = p.window.front() {
            if now.duration_since(front) >= win {
                p.window.pop_front();
            } else {
                break;
            }
        }
        // In account_empty drip mode, allow at most 1 write per 10.5s globally so zero concurrent bursts hit 429!
        if let Some(du) = p.drip_until {
            if now < du {
                if let Some(last) = p.last_grant {
                    if now.duration_since(last) < Duration::from_millis(ARCUS_DRIP_SPACING_MS) {
                        return false;
                    }
                }
                p.window.push_back(now);
                p.last_grant = Some(now);
                return true;
            }
            p.drip_until = None;
        }
        let cap = if is_modify {
            ARCUS_MODIFY_MAX_10S
        } else {
            ARCUS_ORDER_MAX_10S
        };
        if p.window.len() >= cap {
            return false;
        }
        // Smooth burst recovery: require >=200ms spacing between consecutive modifies so slots
        // never fire simultaneously and drain the 10-second window in 50ms!
        if is_modify {
            if let Some(&last) = p.window.back() {
                if now.duration_since(last) < Duration::from_millis(ARCUS_MIN_SPACING_MS) {
                    return false;
                }
            }
        }
        p.window.push_back(now);
        p.last_grant = Some(now);
        true
    }

    /// Generate a strictly increasing Arcus `X-Timestamp` (ns), stepping by >= 1us on same-microsecond concurrency.
    fn next_ts_ns(&self) -> i64 {
        let raw = now_ns();
        let mut prev = self.last_ts_ns.load(Ordering::Relaxed);
        loop {
            let next = raw.max(prev + 1_000);
            match self.last_ts_ns.compare_exchange_weak(
                prev,
                next,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return next,
                Err(cur) => prev = cur,
            }
        }
    }

    pub async fn load_markets(&self, symbols: &[(String, Option<String>)]) -> Result<Vec<String>> {
        if symbols.is_empty() {
            return Ok(Vec::new());
        }
        let body: Value = self
            .http
            .get(format!("{ARCUS_REST_URL}/v1/markets"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let markets = body
            .get("markets")
            .and_then(|m| m.as_array())
            .ok_or_else(|| anyhow!("Arcus /v1/markets missing markets"))?;

        let mut loaded = Vec::new();
        for (sym, ov) in symbols {
            let want = ov.as_deref().unwrap_or(sym.as_str()).to_uppercase();
            let want_usd = format!("{want}-USD");
            let found = markets.iter().find(|m| {
                let st = m.get("status").and_then(|v| v.as_str()).unwrap_or("");
                let name = m
                    .get("marketDisplayName")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_uppercase();
                st == "ONLINE" && (name == want || name == want_usd)
            });

            if let Some(m) = found {
                let mname = m["marketDisplayName"].as_str().unwrap_or("").to_string();
                let mid = m["marketId"].as_i64().unwrap_or(0);
                let tick_str = m.get("tickSize").and_then(|v| v.as_str()).unwrap_or("0.01");
                let step_str = m.get("stepSize").and_then(|v| v.as_str()).unwrap_or("0.001");
                let tick = tick_str.parse::<f64>().unwrap_or(0.01);
                let step = step_str.parse::<f64>().unwrap_or(0.001);
                let min_base = m
                    .get("minOrderSize")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(step);
                let min_ntl = m
                    .get("minOrderNotional")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(5.0);
                let imf = m
                    .get("initialMarginFraction")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.1);
                // Arcus reports market fees in ppm (1 bp = 100 ppm):
                // US equities have custom 0bp maker / 2.25bp taker; crypto defaults to 1.50bp maker / 4.50bp taker.
                let maker_fee_bps = m
                    .get("effectiveMakerFeePpm")
                    .or_else(|| m.get("baseMakerFeePpm"))
                    .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok())))
                    .map(|ppm| ppm / 100.0)
                    .unwrap_or(0.0);
                let taker_fee_bps = m
                    .get("effectiveTakerFeePpm")
                    .or_else(|| m.get("baseTakerFeePpm"))
                    .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok())))
                    .map(|ppm| ppm / 100.0)
                    .unwrap_or(4.5);
                let mut tick_tiers: Vec<(f64, f64)> = m
                    .get("tickTiers")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        let mut tiers: Vec<(f64, f64)> = arr
                            .iter()
                            .filter_map(|row| {
                                let t = row.get("tick").and_then(|v| {
                                    v.as_f64()
                                        .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
                                })?;
                                if t <= 0.0 || !t.is_finite() {
                                    return None;
                                }
                                let up_to = row
                                    .get("upToPrice")
                                    .and_then(|v| {
                                        v.as_f64().or_else(|| {
                                            v.as_str().and_then(|s| s.parse::<f64>().ok())
                                        })
                                    })
                                    .unwrap_or(f64::INFINITY);
                                Some((up_to, t))
                            })
                            .collect();
                        tiers.sort_by(|a, b| {
                            a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal)
                        });
                        tiers
                    })
                    .unwrap_or_default();
                if tick_tiers.len() == 1 && (tick_tiers[0].1 - tick).abs() <= 1e-12 {
                    tick_tiers.clear();
                }
                let tier_cnt = tick_tiers.len();
                let spec = InstrumentSpec {
                    venue: VenueId::Arcus,
                    symbol: sym.clone(),
                    venue_symbol: mname.clone(),
                    market_id: mid,
                    price_decimals: count_decimals(tick_str),
                    size_decimals: count_decimals(step_str),
                    tick_size: tick,
                    step_size: step,
                    min_base,
                    min_notional: min_ntl,
                    maker_fee_bps,
                    taker_fee_bps,
                    max_leverage: if imf > 0.0 { 1.0 / imf } else { 10.0 },
                    use_hl_sigfig: false,
                    tick_tiers,
                };
                self.specs
                    .write()
                    .insert((VenueId::Arcus, sym.clone()), spec);
                self.books
                    .write()
                    .entry((VenueId::Arcus, sym.clone()))
                    .or_insert_with(OrderBook::new);
                self.market_to_sym.write().insert(mname.clone(), sym.clone());
                self.sym_to_market.write().insert(sym.clone(), mname.clone());
                info!(
                    "[arcus] loaded {} -> {} id={} tick={} tiers={} step={} min_ntl=${} fee={:.2}/{:.2}bp",
                    sym, mname, mid, tick_str, tier_cnt, step_str, min_ntl, maker_fee_bps, taker_fee_bps
                );
                loaded.push(sym.clone());
            } else {
                warn!("[arcus] symbol {} not found ONLINE", sym);
            }
        }
        Ok(loaded)
    }

    pub fn spawn_tasks(
        self: &Arc<Self>,
        market_tx: mpsc::UnboundedSender<MarketEvent>,
        private_tx: Option<mpsc::UnboundedSender<PrivateEvent>>,
        funding_poll_sec: u64,
        shutdown: watch::Receiver<bool>,
    ) {
        self.spawn_public_ws(market_tx.clone(), shutdown.clone());
        if funding_poll_sec > 0 {
            self.spawn_funding_poller(market_tx, funding_poll_sec, shutdown.clone());
        }
        if let (Some(_), Some(ptx)) = (&self.signer, private_tx) {
            self.spawn_private_ws(ptx, shutdown.clone());
            self.spawn_dms(shutdown);
        }
    }

    fn spawn_public_ws(
        self: &Arc<Self>,
        market_tx: mpsc::UnboundedSender<MarketEvent>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut backoff_ms = 500u64;
            while !*shutdown.borrow() {
                match tokio_tungstenite::connect_async(ARCUS_WS_URL).await {
                    Ok((ws_stream, _)) => {
                        backoff_ms = 500;
                        info!("[arcus] public WS connected");
                        let (mut sink, mut read) = ws_stream.split();
                        let markets: Vec<String> =
                            this.sym_to_market.read().values().cloned().collect();
                        let mut seq_map: HashMap<String, (u64, bool)> = HashMap::new();

                        // Clear stale books before fresh snapshot
                        {
                            let mut books = this.books.write();
                            for ((v, _), b) in books.iter_mut() {
                                if *v == VenueId::Arcus {
                                    b.clear();
                                }
                            }
                        }

                        for m in &markets {
                            let sub = json!({
                                "type": "subscribe",
                                "channel": "l2OrderbookUpdates",
                                "id": m,
                                "nLevels": 100
                            });
                            if sink.send(Message::Text(sub.to_string())).await.is_err() {
                                break;
                            }
                            if this.subscribe_trades {
                                let tsub = json!({
                                    "type": "subscribe",
                                    "channel": "trades",
                                    "id": m
                                });
                                if sink.send(Message::Text(tsub.to_string())).await.is_err() {
                                    break;
                                }
                            }
                        }
                        this.public_ready.store(true, Ordering::SeqCst);
                        let _ = market_tx.send(MarketEvent::StreamUp(VenueId::Arcus));

                        let mut ping_iv = tokio::time::interval(Duration::from_secs(15));
                        ping_iv.tick().await;

                        loop {
                            tokio::select! {
                                _ = shutdown.changed() => {
                                    if *shutdown.borrow() { break; }
                                }
                                _ = ping_iv.tick() => {
                                    if sink.send(Message::Ping(vec![])).await.is_err() {
                                        break;
                                    }
                                }
                                frame = read.next() => {
                                    match frame {
                                        Some(Ok(Message::Text(txt))) => {
                                            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                                if let Some(resub_market) = this.handle_public_msg(&v, &mut seq_map, &market_tx) {
                                                    warn!("[arcus] resnapshot {} (gap or crossed book)", resub_market);
                                                    let _ = sink.send(Message::Text(json!({
                                                        "type": "unsubscribe",
                                                        "channel": "l2OrderbookUpdates",
                                                        "id": &resub_market
                                                    }).to_string())).await;
                                                    let _ = sink.send(Message::Text(json!({
                                                        "type": "subscribe",
                                                        "channel": "l2OrderbookUpdates",
                                                        "id": &resub_market,
                                                        "nLevels": 100
                                                    }).to_string())).await;
                                                }
                                            }
                                        }
                                        Some(Ok(Message::Pong(_))) => {
                                            let mut books = this.books.write();
                                            for ((vid, _), b) in books.iter_mut() {
                                                if *vid == VenueId::Arcus {
                                                    b.touch();
                                                }
                                            }
                                        }
                                        Some(Ok(Message::Ping(p))) => {
                                            let _ = sink.send(Message::Pong(p)).await;
                                        }
                                        Some(Ok(Message::Close(_))) | None => break,
                                        Some(Err(e)) => {
                                            warn!("[arcus] public WS error: {}", e);
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        this.public_ready.store(false, Ordering::SeqCst);
                        let _ = market_tx.send(MarketEvent::StreamDown(VenueId::Arcus));
                    }
                    Err(e) => {
                        warn!("[arcus] public WS connect error: {} — retry in {}ms", e, backoff_ms);
                    }
                }
                if *shutdown.borrow() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms * 2).min(15_000);
            }
        });
    }

    /// Returns `Some(market_name)` if a sequence gap or crossed book occurred requiring single-market resnapshot.
    fn handle_public_msg(
        &self,
        msg: &Value,
        seq_map: &mut HashMap<String, (u64, bool)>,
        market_tx: &mpsc::UnboundedSender<MarketEvent>,
    ) -> Option<String> {
        let t = msg.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let ch = msg.get("channel").and_then(|v| v.as_str()).unwrap_or("");
        if ch == "trades" && t == "channel_data" {
            let mname = msg.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let sym = self.market_to_sym.read().get(mname).cloned()?;
            let recv_ts = now_us();
            if let Some(arr) = msg.get("contents").and_then(|v| v.as_array()) {
                for item in arr {
                    let side = match item.get("side").and_then(|v| v.as_str()).unwrap_or("") {
                        "BUY" | "buy" | "B" => Side::Buy,
                        "SELL" | "sell" | "A" | "S" => Side::Sell,
                        _ => continue,
                    };
                    let price = item
                        .get("price")
                        .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                        .unwrap_or(0.0);
                    let qty = item
                        .get("size")
                        .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                        .unwrap_or(0.0);
                    let raw_ts = item
                        .get("timestamp")
                        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                        .unwrap_or(recv_ts);
                    let ts_ms = if raw_ts >= 10_000_000_000_000 {
                        raw_ts / 1000
                    } else {
                        raw_ts
                    };
                    if price > 0.0 && qty > 0.0 {
                        let _ = market_tx.send(MarketEvent::Trade {
                            venue: VenueId::Arcus,
                            symbol: sym.clone(),
                            side,
                            price,
                            qty,
                            ts_ms,
                            recv_ts_us: recv_ts,
                        });
                    }
                }
            }
            return None;
        }
        if ch != "l2OrderbookUpdates" {
            return None;
        }
        let mname = msg.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let sym = self.market_to_sym.read().get(mname).cloned()?;
        let c = msg.get("contents")?;
        let seq = c
            .get("lastSequenceId")
            .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
            .unwrap_or(0);
        let parse_lvls = |key: &str| -> Vec<(f64, f64)> {
            c.get(key)
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|pair| {
                            let a = pair.as_array()?;
                            let px = a.first()?.as_str()?.parse::<f64>().ok()?;
                            let sz = a.get(1)?.as_str()?.parse::<f64>().ok()?;
                            Some((px, sz))
                        })
                        .collect()
                })
                .unwrap_or_default()
        };

        let recv_ts = now_us();
        if t == "subscribed" {
            let bids = parse_lvls("bids");
            let asks = parse_lvls("asks");
            {
                let mut books = self.books.write();
                if let Some(b) = books.get_mut(&(VenueId::Arcus, sym.clone())) {
                    b.apply_snapshot(bids, asks, seq);
                }
            }
            seq_map.insert(sym.clone(), (seq, false));
            let _ = market_tx.send(MarketEvent::BookUpdated {
                venue: VenueId::Arcus,
                symbol: sym,
                recv_ts_us: recv_ts,
            });
            return None;
        }
        if t == "channel_data" {
            let entry = seq_map.get_mut(&sym)?;
            let (last_seq, applying) = *entry;
            if seq <= last_seq {
                return None;
            }
            if applying && seq != last_seq + 1 {
                // Gap detected -> clear book, notify engine to cancel stale quotes, and resubscribe this market!
                seq_map.remove(&sym);
                if let Some(b) = self.books.write().get_mut(&(VenueId::Arcus, sym.clone())) {
                    b.clear();
                }
                let _ = market_tx.send(MarketEvent::BookUpdated {
                    venue: VenueId::Arcus,
                    symbol: sym,
                    recv_ts_us: recv_ts,
                });
                return Some(mname.to_string());
            }
            *entry = (seq, true);
            let bids = parse_lvls("bids");
            let asks = parse_lvls("asks");
            let mut crossed = false;
            {
                let mut books = self.books.write();
                if let Some(b) = books.get_mut(&(VenueId::Arcus, sym.clone())) {
                    b.apply_delta(bids, asks, seq);
                    if b.is_crossed() {
                        warn!(
                            "[arcus] crossed book detected on {} (bid={:?} ask={:?}) — resnapshotting",
                            sym,
                            b.best_bid(),
                            b.best_ask()
                        );
                        b.clear();
                        crossed = true;
                    }
                }
            }
            if crossed {
                seq_map.remove(&sym);
                let _ = market_tx.send(MarketEvent::BookUpdated {
                    venue: VenueId::Arcus,
                    symbol: sym,
                    recv_ts_us: recv_ts,
                });
                return Some(mname.to_string());
            }
            let _ = market_tx.send(MarketEvent::BookUpdated {
                venue: VenueId::Arcus,
                symbol: sym,
                recv_ts_us: recv_ts,
            });
        }
        None
    }

    fn spawn_private_ws(
        self: &Arc<Self>,
        private_tx: mpsc::UnboundedSender<PrivateEvent>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut backoff_ms = 500u64;
            let mut deduper = FillDeduper::new(4096);
            while !*shutdown.borrow() {
                let signer = match &this.signer {
                    Some(s) => s,
                    None => return,
                };
                match tokio_tungstenite::connect_async(ARCUS_WS_URL).await {
                    Ok((ws_stream, _)) => {
                        backoff_ms = 500;
                        info!("[arcus] private WS connected");
                        let (mut sink, mut read) = ws_stream.split();
                        let markets: Vec<String> =
                            this.sym_to_market.read().values().cloned().collect();
                        for m in &markets {
                            for ch in ["orders", "userFills"] {
                                let sub = json!({
                                    "type": "subscribe",
                                    "channel": ch,
                                    "id": signer.address,
                                    "accountIndex": signer.account_index,
                                    "market": m
                                });
                                let _ = sink.send(Message::Text(sub.to_string())).await;
                            }
                        }
                        this.private_ready.store(true, Ordering::SeqCst);
                        let _ = private_tx.send(PrivateEvent::StreamReady(VenueId::Arcus));

                        let mut ping_iv = tokio::time::interval(Duration::from_secs(15));
                        ping_iv.tick().await;
                        loop {
                            tokio::select! {
                                _ = shutdown.changed() => {
                                    if *shutdown.borrow() { break; }
                                }
                                _ = ping_iv.tick() => {
                                    if sink.send(Message::Ping(vec![])).await.is_err() {
                                        break;
                                    }
                                }
                                frame = read.next() => {
                                    match frame {
                                        Some(Ok(Message::Text(txt))) => {
                                            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                                this.handle_private_msg(&v, &private_tx, &mut deduper);
                                            }
                                        }
                                        Some(Ok(Message::Ping(p))) => {
                                            let _ = sink.send(Message::Pong(p)).await;
                                        }
                                        Some(Ok(Message::Close(_))) | None => break,
                                        Some(Err(e)) => {
                                            warn!("[arcus] private WS error: {}", e);
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        this.private_ready.store(false, Ordering::SeqCst);
                        let _ = private_tx.send(PrivateEvent::StreamDown(VenueId::Arcus));
                    }
                    Err(e) => {
                        warn!("[arcus] private WS connect error: {} — retry in {}ms", e, backoff_ms);
                    }
                }
                if *shutdown.borrow() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                backoff_ms = (backoff_ms * 2).min(15_000);
            }
        });
    }

    fn handle_private_msg(
        &self,
        msg: &Value,
        private_tx: &mpsc::UnboundedSender<PrivateEvent>,
        deduper: &mut FillDeduper,
    ) {
        let t = msg.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let ch = msg.get("channel").and_then(|v| v.as_str()).unwrap_or("");
        if t != "subscribed" && t != "channel_data" {
            return;
        }
        let recv_ts = now_us();
        let contents = match msg.get("contents") {
            Some(c) => c,
            None => return,
        };

        if ch == "userFills" {
            // Skip initial snapshot replay on subscribe so historical fills aren't hedged
            if t == "subscribed"
                || contents
                    .get("isSnapshot")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false)
            {
                return;
            }
            let top_market = msg.get("market").and_then(|x| x.as_str()).unwrap_or("");
            let items: Vec<&Value> = if let Some(arr) = contents.get("fills").and_then(|x| x.as_array()) {
                arr.iter().collect()
            } else if let Some(arr) = contents.as_array() {
                arr.iter().collect()
            } else if contents.is_object() {
                vec![contents]
            } else {
                vec![]
            };
            // Coalesce partial fills from the same WS frame sharing (symbol, side, order_id, is_maker)
            // into a single VWAP FillEvent so sweeps trigger ONE combined hedge instead of N serial hedges!
            let mut coalesced: Vec<FillEvent> = Vec::with_capacity(items.len());
            for d in items {
                let mname = d
                    .get("marketDisplayName")
                    .and_then(|x| x.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(top_market);
                let sym = match self.market_to_sym.read().get(mname).cloned() {
                    Some(s) => s,
                    None => continue,
                };
                let oid = d.get("orderId").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let tid = d
                    .get("tradeId")
                    .map(|x| x.to_string().trim_matches('"').to_string())
                    .unwrap_or_default();
                if oid.is_empty() || tid.is_empty() || !deduper.insert_if_new(format!("arc:{oid}:{tid}")) {
                    continue;
                }
                let qty = parse_json_f64(d.get("size")).abs();
                let px = parse_json_f64(d.get("price"));
                if qty <= 1e-12 || px <= 0.0 {
                    continue;
                }
                let side = match d.get("side").and_then(|x| x.as_str()) {
                    Some("BUY") => Side::Buy,
                    Some("SELL") => Side::Sell,
                    _ => continue,
                };
                let fee = parse_json_f64(d.get("fee"));
                let cloid = d.get("clientId").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let ex_ts = d.get("createdAt").and_then(|x| x.as_i64()).unwrap_or(recv_ts);
                let is_maker = d
                    .get("role")
                    .or_else(|| d.get("liquidity"))
                    .and_then(|x| x.as_str())
                    .map(|s| s.eq_ignore_ascii_case("MAKER"))
                    .unwrap_or(true);
                if let Some(prev) = coalesced.iter_mut().find(|f| {
                    f.symbol == sym
                        && f.side == side
                        && f.order_id == oid
                        && f.is_maker == is_maker
                }) {
                    let new_qty = prev.qty_delta + qty;
                    prev.price = (prev.price * prev.qty_delta + px * qty) / new_qty;
                    prev.qty_delta = new_qty;
                    prev.fee_usd += fee;
                    prev.trade_id.push('+');
                    prev.trade_id.push_str(&tid);
                    prev.exchange_ts_us = prev.exchange_ts_us.max(ex_ts);
                } else {
                    coalesced.push(FillEvent {
                        venue: VenueId::Arcus,
                        symbol: sym,
                        order_id: oid,
                        client_order_id: cloid,
                        trade_id: tid,
                        side,
                        qty_delta: qty,
                        price: px,
                        fee_usd: fee,
                        is_maker,
                        exchange_ts_us: ex_ts,
                        recv_ts_us: recv_ts,
                    });
                }
            }
            for ev in coalesced {
                let _ = private_tx.send(PrivateEvent::Fill(ev));
            }
        } else if ch == "orders" {
            let top_market = msg.get("market").and_then(|x| x.as_str()).unwrap_or("");
            let items: Vec<&Value> = if t == "subscribed"
                && contents.get("isSnapshot").and_then(|x| x.as_bool()).unwrap_or(false)
            {
                contents
                    .get("openOrders")
                    .or_else(|| contents.get("orders"))
                    .and_then(|a| a.as_array())
                    .map(|a| a.iter().collect())
                    .unwrap_or_default()
            } else if let Some(arr) = contents.get("orders").and_then(|a| a.as_array()) {
                arr.iter().collect()
            } else if contents.is_object() {
                vec![contents]
            } else {
                vec![]
            };

            for d in items {
                let mname = d
                    .get("marketDisplayName")
                    .and_then(|x| x.as_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(top_market);
                let sym = match self.market_to_sym.read().get(mname).cloned() {
                    Some(s) => s,
                    None => continue,
                };
                let oid = d.get("orderId").and_then(|x| x.as_str()).unwrap_or("").to_string();
                if oid.is_empty() {
                    continue;
                }
                let st_str = d.get("status").and_then(|x| x.as_str()).unwrap_or("");
                let cancel_reason = d
                    .get("cancelReason")
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                // Arcus emits a synthetic CANCELED frame (cancelReason="MODIFY_CANCELED") right
                // before the updated OPEN frame with the same orderId whenever /v1/modifyOrder succeeds.
                // Never treat MODIFY_CANCELED as a terminal order cancellation!
                if st_str == "CANCELED" && cancel_reason == "MODIFY_CANCELED" {
                    continue;
                }
                let rej_reason = d
                    .get("rejectionReason")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let status = map_arcus_status(st_str, &rej_reason);
                let side = match d.get("side").and_then(|x| x.as_str()) {
                    Some("BUY") => Side::Buy,
                    _ => Side::Sell,
                };
                let orig = parse_json_f64(d.get("originalSize")).abs();
                let rem = parse_json_f64(d.get("remainingSize")).abs();
                let filled = (orig - rem).max(0.0);
                let px = parse_json_f64(d.get("price"));
                let avg_px = d.get("avgFillPrice").map(|v| parse_json_f64(Some(v))).filter(|x| *x > 0.0);
                let cloid = d.get("clientId").and_then(|x| x.as_str()).unwrap_or("").to_string();

                let ev = OrderUpdateEvent {
                    venue: VenueId::Arcus,
                    symbol: sym,
                    order_id: oid.clone(),
                    client_order_id: cloid,
                    side,
                    status,
                    price: px,
                    orig_qty: orig,
                    filled_qty: filled,
                    avg_px,
                    reason: if rej_reason.is_empty() { None } else { Some(rej_reason) },
                    recv_ts_us: recv_ts,
                };

                if status.is_terminal() {
                    if let Some(tx) = self.taker_waiters.lock().remove(&oid) {
                        let _ = tx.send(ev.clone());
                    }
                }
                let _ = private_tx.send(PrivateEvent::OrderUpdate(ev));
            }
        }
    }

    fn spawn_dms(self: &Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                if *shutdown.borrow() {
                    break;
                }
                match this.arm_dms().await {
                    Ok(()) => {
                        if !this.dms_armed.swap(true, Ordering::SeqCst) {
                            info!("[arcus] Dead Man's Switch armed (180s TTL, 60s refresh)");
                        }
                    }
                    Err(e) => {
                        warn!("[arcus] DMS refresh failed: {}", e);
                    }
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(DMS_REFRESH_SEC)) => {}
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() { break; }
                    }
                }
            }
        });
    }

    pub async fn arm_dms(&self) -> Result<()> {
        let signer = self.signer.as_ref().ok_or_else(|| anyhow!("no signer"))?;
        let mut body = BTreeMap::new();
        body.insert("accountIndex", json!(signer.account_index));
        body.insert("address", json!(signer.address));
        body.insert("time", json!(now_us() + DMS_ARM_US));
        let ts_ns = self.next_ts_ns();
        let hdrs = signer.headers_legacy("scheduleCancel", &body, ts_ns);
        let body_str = ArcusSigner::canonical_json(&body);
        let mut req = self
            .http
            .post(format!("{ARCUS_REST_URL}/v1/scheduleCancel"))
            .query(&[("address", &signer.address)])
            .header("Content-Type", "application/json")
            .body(body_str);
        for (k, v) in hdrs {
            req = req.header(k, v);
        }
        let resp = req.send().await?;
        let st = resp.status();
        let txt = resp.text().await?;
        if !st.is_success() {
            return Err(anyhow!("scheduleCancel HTTP {}: {}", st.as_u16(), txt));
        }
        Ok(())
    }

    fn spawn_funding_poller(
        self: &Arc<Self>,
        market_tx: mpsc::UnboundedSender<MarketEvent>,
        poll_sec: u64,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_secs(poll_sec.max(10)));
            loop {
                tokio::select! {
                    _ = iv.tick() => {
                        if let Ok(resp) = this.http.get(format!("{ARCUS_REST_URL}/v1/markets")).send().await {
                            if let Ok(body) = resp.json::<Value>().await {
                                let ts = now_us();
                                if let Some(arr) = body.get("markets").and_then(|m| m.as_array()) {
                                    let map = this.market_to_sym.read().clone();
                                    for m in arr {
                                        let mname = m.get("marketDisplayName").and_then(|v| v.as_str()).unwrap_or("");
                                        if let Some(sym) = map.get(mname) {
                                            if let Some(fr) = m.get("nextFundingRate").and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()) {
                                                let _ = market_tx.send(MarketEvent::Funding(FundingUpdate {
                                                    venue: VenueId::Arcus,
                                                    symbol: sym.clone(),
                                                    hourly_rate: fr,
                                                    mark_px: m.get("oraclePrice").and_then(|v| v.as_str()).and_then(|s| s.parse::<f64>().ok()),
                                                    recv_ts_us: ts,
                                                }));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() { break; }
                    }
                }
            }
        });
    }

    fn next_coi(&self) -> String {
        let seq = self.coi_seq.fetch_add(1, Ordering::Relaxed);
        format!("rs-{}-{}", now_us() / 1_000_000, seq)
    }

    fn good_til_us() -> i64 {
        now_us() + 35 * 24 * 3600 * 1_000_000
    }

    async fn post_signed(
        &self,
        path: &str,
        body: &Value,
        headers: [(String, String); 3],
    ) -> Result<(u16, Value, i64)> {
        let signer = self.signer.as_ref().ok_or_else(|| anyhow!("no signer"))?;
        let t0 = now_us();
        let body_str = serde_json::to_string(body)?;
        let mut req = self
            .http
            .post(format!("{ARCUS_REST_URL}{path}"))
            .query(&[("address", &signer.address)])
            .header("Content-Type", "application/json")
            .body(body_str);
        for (k, v) in headers {
            req = req.header(k, v);
        }
        let resp = req.send().await?;
        let st = resp.status().as_u16();
        let text = resp.text().await?;
        let rtt = now_us() - t0;
        let val = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!({"raw": text}));
        Ok((st, val, rtt))
    }

    /// Place ALO order with explicit TIF signature enum (Arcus docs: 3=ALO, legacy fallback 2).
    async fn place_alo_inner(&self, req: &MakerOrderReq, tif_sig_enum: i64) -> SubmitOutcome {
        let signer = match &self.signer {
            Some(s) => s,
            None => {
                return SubmitOutcome {
                    status: OrderStatus::Rejected,
                    order_id: None,
                    client_order_id: req.client_order_id.clone(),
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: false,
                    err: Some("no signer".into()),
                    rtt_us: 0,
                };
            }
        };
        let spec = match self.specs.read().get(&(VenueId::Arcus, req.symbol.clone())).cloned() {
            Some(s) => s,
            None => {
                return SubmitOutcome {
                    status: OrderStatus::Rejected,
                    order_id: None,
                    client_order_id: req.client_order_id.clone(),
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: false,
                    err: Some("spec missing".into()),
                    rtt_us: 0,
                };
            }
        };
        let is_buy = matches!(req.side, Side::Buy);
        let px = spec.round_price(req.price, !is_buy);
        let qty = spec.floor_qty(req.qty);
        let ts_ns = self.next_ts_ns();
        let gtd_us = Self::good_til_us();
        let coi = if req.client_order_id.is_empty() {
            self.next_coi()
        } else {
            req.client_order_id.clone()
        };
        let px_ticks = (px / spec.tick_size).round() as i64;
        let qty_quantums = (qty / spec.step_size).round() as i64;

        let mut body = json!({
            "address": signer.address,
            "marketId": spec.market_id,
            "accountIndex": signer.account_index,
            "orderSide": if is_buy { "BUY" } else { "SELL" },
            "orderType": "LIMIT",
            "timeInForce": "ALO",
            "quantity": spec.format_qty(qty),
            "price": spec.format_price(px),
            "goodTilTime": gtd_us.to_string(),
            "timestamp": ts_ns,
            "clientId": coi,
        });
        if req.reduce_only {
            body["reduceOnly"] = json!(true);
        }
        let hdrs = signer.headers_typed(
            1,
            spec.market_id,
            ts_ns,
            gtd_us * 1000,
            Some(if is_buy { 0 } else { 1 }),
            Some(px_ticks),
            Some(qty_quantums),
            Some(req.reduce_only),
            Some(tif_sig_enum),
            Some(&coi),
            None,
        );

        match self.post_signed("/v1/placeOrder", &body, hdrs).await {
            Ok((status_code, val, rtt)) => {
                if status_code == 429 {
                    self.record_rate_limit_at(Instant::now(), &val);
                    return SubmitOutcome {
                        status: OrderStatus::Rejected,
                        order_id: None,
                        client_order_id: coi,
                        filled_qty: 0.0,
                        avg_px: None,
                        rate_limited: true,
                        err: Some(format!("HTTP 429: {}", val)),
                        rtt_us: rtt,
                    };
                }
                if status_code >= 400 {
                    let s = val.to_string().to_lowercase();
                    if s.contains("post_only") || s.contains("would_cross") || s.contains("would cross") {
                        return SubmitOutcome {
                            status: OrderStatus::WouldCross,
                            order_id: None,
                            client_order_id: coi,
                            filled_qty: 0.0,
                            avg_px: None,
                            rate_limited: false,
                            err: None,
                            rtt_us: rtt,
                        };
                    }
                    return SubmitOutcome {
                        status: OrderStatus::Rejected,
                        order_id: None,
                        client_order_id: coi,
                        filled_qty: 0.0,
                        avg_px: None,
                        rate_limited: false,
                        err: Some(format!("HTTP {}: {}", status_code, val)),
                        rtt_us: rtt,
                    };
                }
                let oid = val.get("orderId").and_then(|v| v.as_str()).map(|s| s.to_string());
                let st_str = val.get("status").and_then(|v| v.as_str()).unwrap_or("");
                let rej = val.get("rejectionReason").and_then(|v| v.as_str()).unwrap_or("");
                if st_str == "REJECTED" {
                    if rej == "POST_ONLY_WOULD_CROSS" {
                        return SubmitOutcome {
                            status: OrderStatus::WouldCross,
                            order_id: oid,
                            client_order_id: coi,
                            filled_qty: 0.0,
                            avg_px: None,
                            rate_limited: false,
                            err: None,
                            rtt_us: rtt,
                        };
                    }
                    return SubmitOutcome {
                        status: OrderStatus::Rejected,
                        order_id: oid,
                        client_order_id: coi,
                        filled_qty: 0.0,
                        avg_px: None,
                        rate_limited: false,
                        err: Some(rej.to_string()),
                        rtt_us: rtt,
                    };
                }
                SubmitOutcome {
                    status: OrderStatus::Open,
                    order_id: oid,
                    client_order_id: coi,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: false,
                    err: None,
                    rtt_us: rtt,
                }
            }
            Err(e) => SubmitOutcome {
                status: OrderStatus::Unknown,
                order_id: None,
                client_order_id: coi,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                err: Some(e.to_string()),
                rtt_us: 0,
            },
        }
    }
}

#[async_trait]
impl ExchangeAdapter for ArcusAdapter {
    fn venue_id(&self) -> VenueId {
        VenueId::Arcus
    }

    fn supports_maker(&self) -> bool {
        self.signer.is_some()
    }

    fn is_ready_to_trade(&self) -> bool {
        self.signer.is_some()
            && self.public_ready.load(Ordering::Relaxed)
            && self.private_ready.load(Ordering::Relaxed)
            && self.dms_armed.load(Ordering::Relaxed)
    }

    fn try_acquire_maker_slot(&self, is_modify: bool) -> bool {
        self.acquire_order_slot_at(Instant::now(), is_modify)
    }

    async fn place_maker_alo(&self, req: MakerOrderReq) -> SubmitOutcome {
        // Arcus docs specify t=3 for ALO
        self.place_alo_inner(&req, 3).await
    }

    async fn modify_maker(&self, req: ModifyOrderReq) -> SubmitOutcome {
        if self.modify_supported.load(Ordering::Relaxed) {
            let maybe_spec = self.specs.read().get(&(VenueId::Arcus, req.symbol.clone())).cloned();
            if let (Some(signer), Some(spec)) = (&self.signer, maybe_spec) {
                let is_buy = matches!(req.side, Side::Buy);
                let px = spec.round_price(req.new_price, !is_buy);
                let qty = spec.floor_qty(req.new_qty);
                let ts_ns = self.next_ts_ns();
                let gtd_us = Self::good_til_us();
                let px_ticks = (px / spec.tick_size).round() as i64;
                let qty_quantums = (qty / spec.step_size).round() as i64;
                let body = json!({
                    "address": signer.address,
                    "marketId": spec.market_id,
                    "accountIndex": signer.account_index,
                    "orderId": req.order_id,
                    "side": if is_buy { "BUY" } else { "SELL" },
                    "reduceOnly": req.reduce_only,
                    "timeInForce": "ALO",
                    "quantity": spec.format_qty(qty),
                    "price": spec.format_price(px),
                    "goodTilTime": gtd_us.to_string(),
                    "timestamp": ts_ns,
                });
                let hdrs = signer.headers_typed(
                    3,
                    spec.market_id,
                    ts_ns,
                    gtd_us * 1000,
                    Some(if is_buy { 0 } else { 1 }),
                    Some(px_ticks),
                    Some(qty_quantums),
                    Some(req.reduce_only),
                    Some(3), // ALO
                    None,
                    Some(&req.order_id),
                );
                match self.post_signed("/v1/modifyOrder", &body, hdrs).await {
                    Ok((st, val, rtt)) => {
                        if st < 300 {
                            let st_str = val.get("status").and_then(|v| v.as_str()).unwrap_or("");
                            let rej = val.get("rejectionReason").and_then(|v| v.as_str()).unwrap_or("");
                            if st_str == "REJECTED" {
                                let rej_low = rej.to_lowercase();
                                if rej_low.contains("not_found")
                                    || rej_low.contains("not found")
                                    || rej_low.contains("not_open")
                                    || rej_low.contains("filled")
                                    || rej_low.contains("canceled")
                                {
                                    // Order is definitively gone on Arcus -> clear OMS slot to Flat cleanly
                                    return SubmitOutcome {
                                        status: OrderStatus::Rejected,
                                        order_id: Some(req.order_id),
                                        client_order_id: req.old_client_order_id,
                                        filled_qty: 0.0,
                                        avg_px: None,
                                        rate_limited: false,
                                        err: Some(format!("modify order gone: {rej}")),
                                        rtt_us: rtt,
                                    };
                                }
                                // Native modify rejected (e.g. POST_ONLY_WOULD_CROSS): keep old order tracked
                                // as Unknown unless confirmed gone — NEVER spawn a duplicate order!
                                return SubmitOutcome {
                                    status: OrderStatus::Unknown,
                                    order_id: Some(req.order_id),
                                    client_order_id: req.old_client_order_id,
                                    filled_qty: 0.0,
                                    avg_px: None,
                                    rate_limited: false,
                                    err: Some(format!("modify rejected: {rej}")),
                                    rtt_us: rtt,
                                };
                            }
                            let oid = val
                                .get("orderId")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string())
                                .or_else(|| Some(req.order_id.clone()));
                            return SubmitOutcome {
                                status: OrderStatus::Open,
                                order_id: oid,
                                client_order_id: req.old_client_order_id,
                                filled_qty: 0.0,
                                avg_px: None,
                                rate_limited: false,
                                err: None,
                                rtt_us: rtt,
                            };
                        }
                        let val_s = val.to_string();
                        let val_low = val_s.to_lowercase();
                        if st == 404 || val_low.contains("not found") || val_low.contains("not open") || val_low.contains("already") {
                            // Old resting order is definitively gone (already filled/canceled) -> safe to place fresh ALO
                            return self
                                .place_maker_alo(MakerOrderReq {
                                    symbol: req.symbol,
                                    side: req.side,
                                    price: req.new_price,
                                    qty: req.new_qty,
                                    reduce_only: req.reduce_only,
                                    client_order_id: req.new_client_order_id,
                                })
                                .await;
                        }
                        if st == 405 {
                            warn!("[arcus] /v1/modifyOrder returned HTTP 405 — switching to strict cancel+place fallback");
                            self.modify_supported.store(false, Ordering::SeqCst);
                        } else if st == 429 || val_low.contains("post_only") || val_low.contains("would_cross") || val_low.contains("would cross") {
                            if st == 429 {
                                self.record_rate_limit_at(Instant::now(), &val);
                            }
                            return SubmitOutcome {
                                status: OrderStatus::Unknown,
                                order_id: Some(req.order_id),
                                client_order_id: req.old_client_order_id,
                                filled_qty: 0.0,
                                avg_px: None,
                                rate_limited: st == 429,
                                err: Some(val_s),
                                rtt_us: rtt,
                            };
                        } else if val_low.contains("cannotmodifyimmutablefield") {
                            // Immutable field mismatch (or stale zombie order in Arcus cache) — cancel by ID and reset slot cleanly!
                            warn!("[arcus] modifyOrder immutable field error (canceling order {} to reset): {}", req.order_id, val_s);
                            if self.cancel_order(&req.symbol, &req.order_id, &req.old_client_order_id).await.is_ok() {
                                return SubmitOutcome {
                                    status: OrderStatus::Rejected,
                                    order_id: Some(req.order_id),
                                    client_order_id: req.old_client_order_id,
                                    filled_qty: 0.0,
                                    avg_px: None,
                                    rate_limited: false,
                                    err: Some(val_s),
                                    rtt_us: rtt,
                                };
                            }
                            return SubmitOutcome {
                                status: OrderStatus::Unknown,
                                order_id: Some(req.order_id),
                                client_order_id: req.old_client_order_id,
                                filled_qty: 0.0,
                                avg_px: None,
                                rate_limited: false,
                                err: Some(val_s),
                                rtt_us: rtt,
                            };
                        } else {
                            // Never silently ignore unexpected modifyOrder failures — log WARN and keep old order tracked!
                            warn!("[arcus] modifyOrder HTTP {} (keeping old order tracked): {}", st, val_s);
                            return SubmitOutcome {
                                status: OrderStatus::Unknown,
                                order_id: Some(req.order_id),
                                client_order_id: req.old_client_order_id,
                                filled_qty: 0.0,
                                avg_px: None,
                                rate_limited: false,
                                err: Some(format!("HTTP {st}: {val_s}")),
                                rtt_us: rtt,
                            };
                        }
                    }
                    Err(e) => {
                        warn!("[arcus] modifyOrder transport error (keeping old order tracked): {}", e);
                        return SubmitOutcome {
                            status: OrderStatus::Unknown,
                            order_id: Some(req.order_id),
                            client_order_id: req.old_client_order_id,
                            filled_qty: 0.0,
                            avg_px: None,
                            rate_limited: false,
                            err: Some(e.to_string()),
                            rtt_us: 0,
                        };
                    }
                }
            }
        }
        // Strict fallback: MUST confirm old order canceled before placing replacement — NEVER spawn ghost orders!
        if let Err(e) = self
            .cancel_order(&req.symbol, &req.order_id, &req.old_client_order_id)
            .await
        {
            warn!(
                "[arcus] cancel_order failed before fallback replace ({}) — aborting place to prevent ghost orders",
                e
            );
            return SubmitOutcome {
                status: OrderStatus::Unknown,
                order_id: Some(req.order_id),
                client_order_id: req.old_client_order_id,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: e.contains("429"),
                err: Some(format!("cancel_failed: {e}")),
                rtt_us: 0,
            };
        }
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

    async fn cancel_order(&self, symbol: &str, order_id: &str, _client_order_id: &str) -> Result<(), String> {
        let signer = self.signer.as_ref().ok_or_else(|| "no signer".to_string())?;
        let spec = self
            .specs
            .read()
            .get(&(VenueId::Arcus, symbol.to_string()))
            .cloned()
            .ok_or_else(|| "spec missing".to_string())?;
        let ts_ns = self.next_ts_ns();
        let body = json!({
            "kind": "orderId",
            "orderId": order_id,
            "address": signer.address,
            "marketId": spec.market_id,
            "accountIndex": signer.account_index,
            "timestamp": ts_ns,
        });
        let hdrs = signer.headers_typed(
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
        let (st, val, _) = self
            .post_signed("/v1/cancelOrder", &body, hdrs)
            .await
            .map_err(|e| e.to_string())?;
        if st < 400 || st == 404 {
            Ok(())
        } else {
            Err(format!("HTTP {}: {}", st, val))
        }
    }

    async fn cancel_all(&self, symbol: Option<&str>) -> Result<(), String> {
        let signer = self.signer.as_ref().ok_or_else(|| "no signer".to_string())?;
        let target_ids: Vec<i64> = if let Some(s) = symbol {
            self.specs
                .read()
                .get(&(VenueId::Arcus, s.to_string()))
                .map(|sp| vec![sp.market_id])
                .unwrap_or_default()
        } else {
            self.specs
                .read()
                .iter()
                .filter(|((v, _), _)| *v == VenueId::Arcus)
                .map(|(_, sp)| sp.market_id)
                .collect()
        };

        // Prefer cheap by-id /v1/cancelOrder (1 cancel-pool point per order) over /v1/cancelAllOrders
        // (which charges a flat 1,000 cancel-pool points and trips 429 account_partial whenever pool < 1000).
        if let Ok(resp) = self
            .http
            .get(format!("{ARCUS_REST_URL}/v1/openOrders"))
            .query(&[
                ("address", signer.address.as_str()),
                ("accountIndex", &signer.account_index.to_string()),
            ])
            .send()
            .await
        {
            if let Ok(body) = resp.json::<Value>().await {
                if let Some(arr) = body.get("orders").and_then(|v| v.as_array()) {
                    for o in arr {
                        let mid = o.get("marketId").and_then(|v| v.as_i64()).unwrap_or(-1);
                        if !target_ids.contains(&mid) {
                            continue;
                        }
                        let cloid = o.get("clientId").and_then(|v| v.as_str()).unwrap_or("");
                        if cloid.starts_with("vol_")
                            || cloid.starts_with("vol-")
                            || cloid.starts_with("grid_")
                            || cloid.starts_with("grid-")
                        {
                            continue;
                        }
                        let oid = o.get("orderId").and_then(|v| v.as_str()).unwrap_or("");
                        let mname = o.get("marketDisplayName").and_then(|v| v.as_str()).unwrap_or("");
                        let sym = self.market_to_sym.read().get(mname).cloned();
                        if let (false, Some(s)) = (oid.is_empty(), sym) {
                            if let Err(e) = self.cancel_order(&s, oid, "").await {
                                warn!("[arcus] cancel_all by-id {} ({}) failed: {}", oid, s, e);
                            }
                        }
                    }
                    return Ok(());
                }
            }
        }

        // Fallback if GET /v1/openOrders failed
        for mid in target_ids {
            let mut body = BTreeMap::new();
            body.insert("accountIndex", json!(signer.account_index));
            body.insert("address", json!(signer.address));
            body.insert("marketId", json!(mid));
            let ts_ns = self.next_ts_ns();
            let hdrs = signer.headers_legacy("cancelAllOrders", &body, ts_ns);
            let body_str = ArcusSigner::canonical_json(&body);
            let mut req = self
                .http
                .post(format!("{ARCUS_REST_URL}/v1/cancelAllOrders"))
                .query(&[("address", &signer.address)])
                .header("Content-Type", "application/json")
                .body(body_str);
            for (k, v) in hdrs {
                req = req.header(k, v);
            }
            let resp = req.send().await.map_err(|e| e.to_string())?;
            if resp.status().as_u16() >= 400 {
                let txt = resp.text().await.unwrap_or_default();
                warn!("[arcus] cancelAllOrders market_id={} failed: {}", mid, txt);
            }
        }
        Ok(())
    }

    async fn audit_orphan_orders(&self, tracked_order_ids: &std::collections::HashSet<String>) -> usize {
        let Some(signer) = &self.signer else {
            return 0;
        };
        let resp = match self
            .http
            .get(format!("{ARCUS_REST_URL}/v1/openOrders"))
            .query(&[
                ("address", signer.address.as_str()),
                ("accountIndex", &signer.account_index.to_string()),
            ])
            .send()
            .await
        {
            Ok(r) => r,
            Err(_) => return 0,
        };
        let Ok(body) = resp.json::<Value>().await else {
            return 0;
        };
        let Some(arr) = body.get("orders").and_then(|v| v.as_array()) else {
            return 0;
        };
        let now = now_us();
        let mut pruned = 0usize;
        for o in arr {
            let oid = o.get("orderId").and_then(|v| v.as_str()).unwrap_or("");
            if oid.is_empty() || tracked_order_ids.contains(oid) {
                continue;
            }
            let cloid = o.get("clientId").and_then(|v| v.as_str()).unwrap_or("");
            if cloid.starts_with("vol_")
                || cloid.starts_with("vol-")
                || cloid.starts_with("grid_")
                || cloid.starts_with("grid-")
            {
                continue;
            }
            // Grace window (5s) so newly in-flight PendingPlace orders are never falsely pruned
            let created_us = o.get("createdAt").and_then(|v| v.as_i64()).unwrap_or(0);
            if created_us > 0 && now - created_us < 5_000_000 {
                continue;
            }
            let mname = o.get("marketDisplayName").and_then(|v| v.as_str()).unwrap_or("");
            let sym = self.market_to_sym.read().get(mname).cloned();
            if let Some(s) = sym {
                warn!(
                    "[AUDIT] pruning orphan Arcus order {} on {} (px={} rem={})",
                    oid,
                    s,
                    o.get("price").and_then(|v| v.as_str()).unwrap_or("?"),
                    o.get("remainingSize").and_then(|v| v.as_str()).unwrap_or("?")
                );
                if self.cancel_order(&s, oid, "").await.is_ok() {
                    pruned += 1;
                }
            }
        }
        pruned
    }

    async fn send_taker_ioc(&self, req: TakerOrderReq) -> TakerOutcome {
        let send_ts = now_us();
        let signer = match &self.signer {
            Some(s) => s,
            None => {
                return TakerOutcome {
                    status: OrderStatus::Rejected,
                    order_id: None,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: false,
                    margin_rejected: false,
                    unresolved: false,
                    err: Some("no signer".into()),
                    send_ts_us: send_ts,
                    ack_ts_us: now_us(),
                    fill_ts_us: now_us(),
                };
            }
        };
        let spec = match self.specs.read().get(&(VenueId::Arcus, req.symbol.clone())).cloned() {
            Some(s) => s,
            None => {
                return TakerOutcome {
                    status: OrderStatus::Rejected,
                    order_id: None,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: false,
                    margin_rejected: false,
                    unresolved: false,
                    err: Some("spec missing".into()),
                    send_ts_us: send_ts,
                    ack_ts_us: now_us(),
                    fill_ts_us: now_us(),
                };
            }
        };
        let is_buy = matches!(req.side, Side::Buy);
        let px = spec.round_price(req.limit_px, is_buy);
        let qty = spec.floor_qty(req.qty);
        let ts_ns = self.next_ts_ns();
        let gtd_us = Self::good_til_us();
        let mut body = json!({
            "address": signer.address,
            "marketId": spec.market_id,
            "accountIndex": signer.account_index,
            "orderSide": if is_buy { "BUY" } else { "SELL" },
            "orderType": "MARKET",
            "quantity": spec.format_qty(qty),
            "price": spec.format_price(px),
            "timeInForce": "IOC",
            "goodTilTime": gtd_us.to_string(),
            "timestamp": ts_ns,
        });
        if req.reduce_only {
            body["reduceOnly"] = json!(true);
        }
        let hdrs = signer.headers_typed(
            1,
            spec.market_id,
            ts_ns,
            gtd_us * 1000,
            Some(if is_buy { 0 } else { 1 }),
            Some((px / spec.tick_size).round() as i64),
            Some((qty / spec.step_size).round() as i64),
            Some(req.reduce_only),
            Some(2), // IOC
            None,
            None,
        );
        let (st, val, _) = match self.post_signed("/v1/placeOrder", &body, hdrs).await {
            Ok(x) => x,
            Err(e) => {
                let now = now_us();
                return TakerOutcome {
                    status: OrderStatus::Unknown,
                    order_id: None,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: false,
                    margin_rejected: false,
                    unresolved: true,
                    err: Some(e.to_string()),
                    send_ts_us: send_ts,
                    ack_ts_us: now,
                    fill_ts_us: now,
                };
            }
        };
        let ack_ts = now_us();
        if st >= 400 {
            let msg = val.to_string();
            let low = msg.to_lowercase();
            return TakerOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: st == 429 || low.contains("rate"),
                margin_rejected: low.contains("undercollateralized") || low.contains("margin"),
                unresolved: st >= 500,
                err: Some(format!("HTTP {}: {}", st, msg)),
                send_ts_us: send_ts,
                ack_ts_us: ack_ts,
                fill_ts_us: ack_ts,
            };
        }
        let oid = val.get("orderId").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if oid.is_empty() {
            return TakerOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                margin_rejected: false,
                unresolved: false,
                err: Some("no orderId in ACK".into()),
                send_ts_us: send_ts,
                ack_ts_us: ack_ts,
                fill_ts_us: ack_ts,
            };
        }

        // Wait on WS `orders` terminal event first (instant ~10-20ms), fallback REST check after 800ms
        let (tx, rx) = oneshot::channel();
        self.taker_waiters.lock().insert(oid.clone(), tx);
        if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(1200), rx).await {
            return TakerOutcome {
                status: ev.status,
                order_id: Some(oid),
                filled_qty: ev.filled_qty,
                avg_px: ev.avg_px,
                rate_limited: false,
                margin_rejected: ev
                    .reason
                    .as_deref()
                    .map(|r| r.to_lowercase().contains("undercollateralized"))
                    .unwrap_or(false),
                unresolved: false,
                err: if ev.status == OrderStatus::Rejected { ev.reason } else { None },
                send_ts_us: send_ts,
                ack_ts_us: ack_ts,
                fill_ts_us: ev.recv_ts_us,
            };
        }
        self.taker_waiters.lock().remove(&oid);

        // Fallback single REST query if WS missed it
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        while tokio::time::Instant::now() < deadline {
            if let Ok(resp) = self
                .http
                .get(format!("{ARCUS_REST_URL}/v1/order/{oid}"))
                .query(&[
                    ("address", signer.address.as_str()),
                    ("accountIndex", &signer.account_index.to_string()),
                ])
                .send()
                .await
            {
                if let Ok(body) = resp.json::<Value>().await {
                    let order = body.get("order").unwrap_or(&body);
                    let st_s = order.get("status").and_then(|v| v.as_str()).unwrap_or("");
                    let rej = order.get("rejectionReason").and_then(|v| v.as_str()).unwrap_or("");
                    let status = map_arcus_status(st_s, rej);
                    if status.is_terminal() {
                        let orig = parse_json_f64(order.get("originalSize")).abs();
                        let rem = parse_json_f64(order.get("remainingSize")).abs();
                        let filled = (orig - rem).max(0.0);
                        let avg = order.get("avgFillPrice").map(|v| parse_json_f64(Some(v))).filter(|x| *x > 0.0);
                        return TakerOutcome {
                            status,
                            order_id: Some(oid),
                            filled_qty: filled,
                            avg_px: avg,
                            rate_limited: false,
                            margin_rejected: rej.to_lowercase().contains("undercollateralized"),
                            unresolved: false,
                            err: if status == OrderStatus::Rejected { Some(rej.to_string()) } else { None },
                            send_ts_us: send_ts,
                            ack_ts_us: ack_ts,
                            fill_ts_us: now_us(),
                        };
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        TakerOutcome {
            status: OrderStatus::Unknown,
            order_id: Some(oid),
            filled_qty: 0.0,
            avg_px: None,
            rate_limited: false,
            margin_rejected: false,
            unresolved: true,
            err: Some("settle timeout".into()),
            send_ts_us: send_ts,
            ack_ts_us: ack_ts,
            fill_ts_us: now_us(),
        }
    }

    async fn fetch_account_snapshot(&self) -> Result<AccountSnapshot> {
        let signer = self.signer.as_ref().ok_or_else(|| anyhow!("no signer"))?;
        let idx_s = signer.account_index.to_string();
        let acct: Value = self
            .http
            .get(format!("{ARCUS_REST_URL}/v1/account"))
            .query(&[("address", signer.address.as_str()), ("accountIndex", &idx_s)])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let eq = parse_json_f64(acct.get("equity"));
        let free = parse_json_f64(acct.get("freeCollateral"));

        let pos_body: Value = self
            .http
            .get(format!("{ARCUS_REST_URL}/v1/positions"))
            .query(&[("address", signer.address.as_str()), ("accountIndex", &idx_s)])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let mut positions = Vec::new();
        let raw_list: Vec<&Value> = match pos_body.get("positions") {
            Some(Value::Object(m)) => m.values().collect(),
            Some(Value::Array(a)) => a.iter().collect(),
            _ => vec![],
        };
        let m2s = self.market_to_sym.read().clone();
        for p in raw_list {
            let mname = p.get("marketDisplayName").and_then(|v| v.as_str()).unwrap_or("");
            let sym = m2s
                .get(mname)
                .cloned()
                .unwrap_or_else(|| mname.trim_end_matches("-USD").to_uppercase());
            let qty = parse_json_f64(p.get("size")).abs();
            if qty <= 1e-12 {
                continue;
            }
            let side = p.get("side").and_then(|v| v.as_str()).unwrap_or("");
            let signed = if side.eq_ignore_ascii_case("SHORT") {
                -qty
            } else {
                qty
            };
            positions.push(VenuePosition {
                symbol: sym,
                size: signed,
                entry_px: p.get("entryPrice").map(|v| parse_json_f64(Some(v))).filter(|x| *x > 0.0),
                unrealized_pnl: p.get("unrealizedPnl").map(|v| parse_json_f64(Some(v))),
                liq_px: p.get("liquidationPrice").map(|v| parse_json_f64(Some(v))).filter(|x| *x > 0.0),
            });
        }

        Ok(AccountSnapshot {
            venue: Some(VenueId::Arcus),
            equity_usd: eq,
            free_collateral_usd: free,
            margin_used_usd: (eq - free).max(0.0),
            positions,
            ts_us: now_us(),
        })
    }
}

fn map_arcus_status(st: &str, rej: &str) -> OrderStatus {
    match st {
        "FILLED" => OrderStatus::Filled,
        "CANCELED" | "EXPIRED" | "MARGIN_CANCELED" | "TPSL_CANCELED" => OrderStatus::Canceled,
        "OPEN" | "TPSL_PLACED" | "TPSL_TRIGGERED" => OrderStatus::Open,
        "REJECTED" => {
            let low = rej.to_lowercase();
            if low.contains("post_only") || low.contains("would_cross") {
                OrderStatus::WouldCross
            } else if low == "ioc_canceled" || low == "fok_failed" || low == "could_not_fill" {
                OrderStatus::Canceled
            } else {
                OrderStatus::Rejected
            }
        }
        _ => OrderStatus::Unknown,
    }
}

fn count_decimals(s: &str) -> u32 {
    if let Some((_, frac)) = s.split_once('.') {
        frac.trim_end_matches('0').len() as u32
    } else {
        0
    }
}

fn parse_json_f64(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Verifier};

    #[test]
    fn test_arcus_ed25519_canonical_signing() {
        let seed_hex = "0102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f20";
        let sk = SigningKey::from_bytes(&hex::decode(seed_hex).unwrap().try_into().unwrap());
        let pub_hex = hex::encode(sk.verifying_key().to_bytes());
        let signer = ArcusSigner::from_creds("0xAbCd", &pub_hex, seed_hex, 0).unwrap();

        let hdrs = signer.headers_typed(
            1,
            7,
            1796900000000000000,
            1799900000000000000,
            Some(0),
            Some(10500),
            Some(50),
            Some(false),
            Some(3),
            Some("c1"),
            None,
        );
        let sig_bytes = hex::decode(&hdrs[2].1).unwrap();
        let sig = Signature::from_slice(&sig_bytes).unwrap();
        let expected_msg = r#"{"ad":"0xabcd","ai":0,"c":"c1","ct":1796900000000000000,"g":1799900000000000000,"m":7,"op":1,"p":10500,"q":50,"r":0,"s":0,"t":3,"v":1}"#;
        sk.verifying_key()
            .verify(expected_msg.as_bytes(), &sig)
            .expect("signature must verify against canonical sorted JSON");

        // op=3 (modifyOrder) must include immutable s/r/t + id + g + p + q
        let hdrs_mod = signer.headers_typed(
            3,
            6,
            1796900000000000001,
            1799900000000000001,
            Some(0),
            Some(57005),
            Some(100000),
            Some(false),
            Some(3),
            None,
            Some("13910bd9ffde41d2"),
        );
        let sig_mod = Signature::from_slice(&hex::decode(&hdrs_mod[2].1).unwrap()).unwrap();
        let expected_mod = r#"{"ad":"0xabcd","ai":0,"ct":1796900000000000001,"g":1799900000000000001,"id":"13910bd9ffde41d2","m":6,"op":3,"p":57005,"q":100000,"r":0,"s":0,"t":3,"v":1}"#;
        sk.verifying_key()
            .verify(expected_mod.as_bytes(), &sig_mod)
            .expect("op=3 modify signature must include s/r/t/id/g/p/q");
    }

    #[test]
    fn test_arcus_user_fills_nested_parsing() {
        let books = Arc::new(RwLock::new(HashMap::new()));
        let specs = Arc::new(RwLock::new(HashMap::new()));
        let adp = ArcusAdapter::new(None, books, specs);
        adp.market_to_sym.write().insert("MU-USD".into(), "MU".into());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut deduper = FillDeduper::new(64);
        let msg: Value = serde_json::from_str(r#"{
            "type":"channel_data",
            "channel":"userFills",
            "market":"MU-USD",
            "contents":{
                "fills":[{
                    "tradeId":"43069185",
                    "orderId":"1f9b114695f1494f",
                    "marketDisplayName":"MU-USD",
                    "side":"BUY",
                    "size":"0.05",
                    "price":"740.5",
                    "fee":"0.0",
                    "role":"MAKER",
                    "createdAt":1796916390401874
                }]
            }
        }"#).unwrap();
        adp.handle_private_msg(&msg, &tx, &mut deduper);
        let ev = rx.try_recv().expect("must emit FillEvent from nested contents.fills");
        match ev {
            PrivateEvent::Fill(f) => {
                assert_eq!(f.symbol, "MU");
                assert_eq!(f.side, Side::Buy);
                assert!((f.qty_delta - 0.05).abs() < 1e-9);
                assert!(f.is_maker);
            }
            _ => panic!("expected Fill"),
        }
        // Duplicate replay must be dropped
        adp.handle_private_msg(&msg, &tx, &mut deduper);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn test_arcus_user_fills_coalesces_same_frame_partials() {
        let books = Arc::new(RwLock::new(HashMap::new()));
        let specs = Arc::new(RwLock::new(HashMap::new()));
        let adp = ArcusAdapter::new(None, books, specs);
        adp.market_to_sym.write().insert("HYPE-USD".into(), "HYPE".into());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut deduper = FillDeduper::new(64);
        let msg: Value = serde_json::from_str(r#"{
            "type":"channel_data",
            "channel":"userFills",
            "market":"HYPE-USD",
            "contents":{
                "fills":[
                    {
                        "tradeId":"1001",
                        "orderId":"ord-A",
                        "marketDisplayName":"HYPE-USD",
                        "side":"SELL",
                        "size":"0.263",
                        "price":"59.10",
                        "fee":"0.0022",
                        "role":"MAKER",
                        "createdAt":1796916390401874
                    },
                    {
                        "tradeId":"1002",
                        "orderId":"ord-A",
                        "marketDisplayName":"HYPE-USD",
                        "side":"SELL",
                        "size":"0.325",
                        "price":"59.12",
                        "fee":"0.0027",
                        "role":"MAKER",
                        "createdAt":1796916390401999
                    },
                    {
                        "tradeId":"1003",
                        "orderId":"ord-B",
                        "marketDisplayName":"HYPE-USD",
                        "side":"BUY",
                        "size":"0.100",
                        "price":"58.90",
                        "fee":"0.0008",
                        "role":"MAKER",
                        "createdAt":1796916390402000
                    }
                ]
            }
        }"#).unwrap();
        adp.handle_private_msg(&msg, &tx, &mut deduper);
        let ev1 = rx.try_recv().expect("must emit coalesced fill for ord-A");
        match ev1 {
            PrivateEvent::Fill(f) => {
                assert_eq!(f.order_id, "ord-A");
                assert_eq!(f.side, Side::Sell);
                assert!((f.qty_delta - 0.588).abs() < 1e-9);
                let expected_vwap = (0.263 * 59.10 + 0.325 * 59.12) / 0.588;
                assert!((f.price - expected_vwap).abs() < 1e-9);
                assert!((f.fee_usd - 0.0049).abs() < 1e-9);
                assert_eq!(f.trade_id, "1001+1002");
            }
            _ => panic!("expected Fill"),
        }
        let ev2 = rx.try_recv().expect("different orderId must remain separate");
        match ev2 {
            PrivateEvent::Fill(f) => {
                assert_eq!(f.order_id, "ord-B");
                assert_eq!(f.side, Side::Buy);
                assert!((f.qty_delta - 0.100).abs() < 1e-9);
            }
            _ => panic!("expected Fill"),
        }
        assert!(rx.try_recv().is_err());
        // Replay of individual tradeId must still be deduplicated
        adp.handle_private_msg(&msg, &tx, &mut deduper);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn test_arcus_modify_canceled_is_ignored() {
        let books = Arc::new(RwLock::new(HashMap::new()));
        let specs = Arc::new(RwLock::new(HashMap::new()));
        let adp = ArcusAdapter::new(None, books, specs);
        adp.market_to_sym.write().insert("HYPE-USD".into(), "HYPE".into());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut deduper = FillDeduper::new(64);
        let msg: Value = serde_json::from_str(r#"{
            "type":"channel_data",
            "channel":"orders",
            "market":"HYPE-USD",
            "contents":{
                "orderId":"52bae22f873d4e1d",
                "clientId":"wsd-1",
                "marketDisplayName":"HYPE-USD",
                "side":"BUY",
                "status":"CANCELED",
                "cancelReason":"MODIFY_CANCELED",
                "price":"57",
                "originalSize":"0.1",
                "filledSize":"0",
                "remainingSize":"0.1"
            }
        }"#).unwrap();
        adp.handle_private_msg(&msg, &tx, &mut deduper);
        assert!(
            rx.try_recv().is_err(),
            "MODIFY_CANCELED must NOT emit a terminal OrderUpdate"
        );
    }

    #[test]
    fn test_arcus_monotonic_ts_ns_never_collides() {
        let books = Arc::new(RwLock::new(HashMap::new()));
        let specs = Arc::new(RwLock::new(HashMap::new()));
        let adp = ArcusAdapter::new(None, books, specs);
        let mut prev = 0i64;
        for _ in 0..1000 {
            let t = adp.next_ts_ns();
            assert!(t >= prev + 1_000, "timestamps must strictly advance by >=1us");
            prev = t;
        }
    }

    #[test]
    fn test_arcus_order_pacer_prevents_burst_429() {
        let books = Arc::new(RwLock::new(HashMap::new()));
        let specs = Arc::new(RwLock::new(HashMap::new()));
        let adp = ArcusAdapter::new(None, books, specs);
        let t0 = Instant::now();
        // Rapid burst of modifies within 50ms -> only first allowed (200ms spacing!)
        assert!(adp.acquire_order_slot_at(t0, true));
        assert!(!adp.acquire_order_slot_at(t0 + Duration::from_millis(50), true));
        // Spaced modifies succeed up to ARCUS_MODIFY_MAX_10S (18), then block modifies while reserving places!
        for i in 1..ARCUS_MODIFY_MAX_10S {
            assert!(adp.acquire_order_slot_at(t0 + Duration::from_millis(250 * i as u64), true));
        }
        let t_full = t0 + Duration::from_millis(250 * ARCUS_MODIFY_MAX_10S as u64);
        assert!(!adp.acquire_order_slot_at(t_full, true), "modify cap reached");
        // Reserved slots still allow fresh places!
        for _ in 0..(ARCUS_ORDER_MAX_10S - ARCUS_MODIFY_MAX_10S) {
            assert!(adp.acquire_order_slot_at(t_full, false));
        }
        assert!(!adp.acquire_order_slot_at(t_full, false), "total 10s cap reached");
        // After 10s window expires past the last burst, slots recover cleanly!
        assert!(adp.acquire_order_slot_at(t_full + Duration::from_secs(11), true));
    }

    #[test]
    fn test_arcus_account_empty_enforces_10s_drip_spacing() {
        let books = Arc::new(RwLock::new(HashMap::new()));
        let specs = Arc::new(RwLock::new(HashMap::new()));
        let adp = ArcusAdapter::new(None, books, specs);
        let t0 = Instant::now();
        let err_val = json!({"error": "rate limited", "reason": "account_empty", "retryAfterMs": 10000});
        adp.record_rate_limit_at(t0, &err_val);

        // Strictly blocked during 10.35s server-mandated cooldown
        assert!(!adp.acquire_order_slot_at(t0 + Duration::from_secs(5), false));
        assert!(!adp.acquire_order_slot_at(t0 + Duration::from_millis(10_200), false));
        // Exactly ONE slot allowed after cooldown expires
        let t1 = t0 + Duration::from_millis(10_400);
        assert!(adp.acquire_order_slot_at(t1, false));
        // Immediately blocked for the next 10.5s (no concurrent burst into 429 wall!)
        assert!(!adp.acquire_order_slot_at(t1 + Duration::from_millis(50), false));
        assert!(!adp.acquire_order_slot_at(t1 + Duration::from_secs(10), true));
        // Next single slot succeeds cleanly after 10.5s drip spacing
        assert!(adp.acquire_order_slot_at(t1 + Duration::from_millis(10_600), false));
    }

    #[test]
    fn test_arcus_public_trade_frame_parsing() {
        let books = Arc::new(RwLock::new(HashMap::new()));
        let specs = Arc::new(RwLock::new(HashMap::new()));
        let adp = ArcusAdapter::new(None, books, specs).with_public_trades(true);
        adp.market_to_sym.write().insert("ENA-USD".into(), "ENA".into());
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut seq_map = HashMap::new();
        let frame = json!({
            "type": "channel_data",
            "channel": "trades",
            "id": "ENA-USD",
            "contents": [{
                "marketDisplayName": "ENA-USD",
                "side": "SELL",
                "price": "0.1277",
                "size": "39.93735",
                "timestamp": 1798354691532673i64
            }]
        });
        assert!(adp.handle_public_msg(&frame, &mut seq_map, &tx).is_none());
        match rx.try_recv().expect("expected MarketEvent::Trade") {
            MarketEvent::Trade { venue, symbol, side, price, qty, ts_ms, .. } => {
                assert_eq!(venue, VenueId::Arcus);
                assert_eq!(symbol, "ENA");
                assert_eq!(side, Side::Sell);
                assert!((price - 0.1277).abs() < 1e-9);
                assert!((qty - 39.93735).abs() < 1e-9);
                assert_eq!(ts_ms, 1798354691532);
            }
            other => panic!("unexpected event {:?}", other),
        }
    }
}
