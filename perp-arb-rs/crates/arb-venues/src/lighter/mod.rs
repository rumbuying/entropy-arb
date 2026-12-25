pub mod ffi;

use crate::traits::{
    ExchangeAdapter, MakerOrderReq, MarketEvent, ModifyOrderReq, PrivateEvent, SharedBooks,
    SharedSpecs, SubmitOutcome, TakerOrderReq, TakerOutcome,
};
use anyhow::{anyhow, Result};
use arb_core::{
    now_ms, now_us, AccountSnapshot, FundingUpdate, InstrumentSpec, OrderBook, OrderStatus,
    OrderUpdateEvent, Side, VenueId, VenuePosition,
};
use async_trait::async_trait;
use ffi::{LighterFfiSigner, SignOrderParams};
use futures_util::{SinkExt, StreamExt};
use parking_lot::{Mutex, RwLock};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

pub const LIGHTER_RH_REST_URL: &str = "https://api.rh.lighter.xyz";
pub const LIGHTER_RH_WS_URL: &str = "wss://api.rh.lighter.xyz/stream";
pub const LIGHTER_RH_CHAIN_ID: i32 = 466324;

pub const LIGHTER_MAIN_REST_URL: &str = "https://mainnet.zklighter.elliot.ai";
pub const LIGHTER_MAIN_WS_URL: &str = "wss://mainnet.zklighter.elliot.ai/stream";
pub const LIGHTER_MAIN_CHAIN_ID: i32 = 304;

const ORDER_TYPE_MARKET: i32 = 1;
const TIF_IOC: i32 = 0;
const DEFAULT_IOC_EXPIRY: i64 = 0;
const AUTH_REFRESH_SEC: u64 = 50 * 60;
const NONCE_ERROR_CODE: i64 = 21104;
/// Maximum markets subscribed per Lighter WS connection (stays well under Lighter's 100-channel/conn cap).
const LIGHTER_WS_SHARD_MAX_MARKETS: usize = 50;

/// Normalize Lighter 1000x meme symbols (`1000PEPE` -> `KPEPE`, etc.) to the unified canonical symbol
/// matching Hyperliquid / Arcus / PopDEX (all verified 1:1 mark-price scale).
pub fn lighter_canonical_symbol(raw: &str) -> String {
    match raw.trim().to_uppercase().as_str() {
        "1000PEPE" => "KPEPE".to_string(),
        "1000BONK" => "KBONK".to_string(),
        "1000SHIB" => "KSHIB".to_string(),
        "1000FLOKI" => "KFLOKI".to_string(),
        other => other.to_string(),
    }
}

/// Reverse alias from canonical `K*` meme symbol to Lighter's native `1000*` symbol.
pub fn lighter_native_alias(canon: &str) -> Option<&'static str> {
    match canon.trim().to_uppercase().as_str() {
        "KPEPE" => Some("1000PEPE"),
        "KBONK" => Some("1000BONK"),
        "KSHIB" => Some("1000SHIB"),
        "KFLOKI" => Some("1000FLOKI"),
        _ => None,
    }
}

/// Sliding 60-second order budget enforcing Lighter's ~40/min ceiling with a dedicated hedge reserve.
pub struct LighterRateLimiter {
    hard_cap: usize,
    hedge_reserve: usize,
    sends: Mutex<VecDeque<Instant>>,
}

impl LighterRateLimiter {
    pub fn new(hard_cap: usize, hedge_reserve: usize) -> Self {
        Self {
            hard_cap: hard_cap.max(5),
            hedge_reserve: hedge_reserve.min(hard_cap),
            sends: Mutex::new(VecDeque::with_capacity(64)),
        }
    }

    fn prune(dq: &mut VecDeque<Instant>, now: Instant) {
        while let Some(&front) = dq.front() {
            if now.duration_since(front) >= Duration::from_secs(60) {
                dq.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn remaining(&self) -> usize {
        let mut dq = self.sends.lock();
        Self::prune(&mut dq, Instant::now());
        self.hard_cap.saturating_sub(dq.len())
    }

    pub fn can_open_upstream(&self) -> bool {
        self.remaining() > self.hedge_reserve
    }

    pub fn try_acquire(&self, is_hedge_priority: bool) -> bool {
        let mut dq = self.sends.lock();
        let now = Instant::now();
        Self::prune(&mut dq, now);
        let limit = if is_hedge_priority {
            self.hard_cap
        } else {
            self.hard_cap.saturating_sub(self.hedge_reserve)
        };
        if dq.len() >= limit {
            return false;
        }
        dq.push_back(now);
        true
    }
}

#[derive(Debug, Clone)]
struct TerminalOrderInfo {
    status: String,
    filled_base: f64,
    avg_px: Option<f64>,
    recv_ts_us: i64,
}

pub struct LighterRhAdapter {
    venue: VenueId,
    rest_url: String,
    ws_url: String,
    http: Client,
    signer: Option<Arc<LighterFfiSigner>>,
    books: SharedBooks,
    specs: SharedSpecs,
    id_to_sym: Arc<RwLock<HashMap<i64, String>>>,
    sym_to_id: Arc<RwLock<HashMap<String, i64>>>,
    public_ready: Arc<AtomicBool>,
    private_ready: Arc<AtomicBool>,
    /// Single-process atomic nonce initialized from `/api/v1/nextNonce`
    nonce: AtomicI64,
    nonce_init: AtomicBool,
    /// Last successful `/api/v1/nextNonce` sync timestamp (epoch us) for 0ms hot-path warm checks
    nonce_synced_us: AtomicI64,
    nonce_refresh_lock: tokio::sync::Mutex<()>,
    /// Serializes sign + submit so nonces arrive strictly in-order and failed local signs never burn a nonce!
    submit_lock: tokio::sync::Mutex<()>,
    coi_seq: AtomicI64,
    ws_tx_seq: AtomicU64,
    /// Active authenticated WS outbound sender for `jsonapi/sendtx`
    priv_ws_tx: Arc<RwLock<Option<mpsc::UnboundedSender<String>>>>,
    /// Pending WS sendtx acks keyed by request id
    pending_sendtx: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    /// Pending order terminal settlements keyed by client_order_index
    pending_orders: Arc<Mutex<HashMap<i64, oneshot::Sender<TerminalOrderInfo>>>>,
    terminal_cache: Arc<Mutex<HashMap<i64, TerminalOrderInfo>>>,
    /// Shared cross-shard WS subscribe pacer so public + private shards never burst past
    /// Lighter's IP/account WS message limit (`30009 Too Many Websocket Messages!`).
    ws_sub_pacer: Arc<tokio::sync::Mutex<Instant>>,
    pub rate_limiter: Arc<LighterRateLimiter>,
}

impl LighterRhAdapter {
    pub fn new(
        signer: Option<Arc<LighterFfiSigner>>,
        books: SharedBooks,
        specs: SharedSpecs,
        rpm_hard: usize,
        rpm_hedge_reserve: usize,
    ) -> Self {
        Self::new_with_endpoint(
            VenueId::LighterRh,
            LIGHTER_RH_REST_URL.to_string(),
            LIGHTER_RH_WS_URL.to_string(),
            signer,
            books,
            specs,
            rpm_hard,
            rpm_hedge_reserve,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_endpoint(
        venue: VenueId,
        rest_url: String,
        ws_url: String,
        signer: Option<Arc<LighterFfiSigner>>,
        books: SharedBooks,
        specs: SharedSpecs,
        rpm_hard: usize,
        rpm_hedge_reserve: usize,
    ) -> Self {
        let http = Client::builder()
            .pool_idle_timeout(Duration::from_secs(75))
            .tcp_keepalive(Duration::from_secs(20))
            .timeout(Duration::from_secs(8))
            .user_agent("Mozilla/5.0")
            .build()
            .expect("reqwest client");
        Self {
            venue,
            rest_url,
            ws_url,
            http,
            signer,
            books,
            specs,
            id_to_sym: Arc::new(RwLock::new(HashMap::new())),
            sym_to_id: Arc::new(RwLock::new(HashMap::new())),
            public_ready: Arc::new(AtomicBool::new(false)),
            private_ready: Arc::new(AtomicBool::new(false)),
            nonce: AtomicI64::new(0),
            nonce_init: AtomicBool::new(false),
            nonce_synced_us: AtomicI64::new(0),
            nonce_refresh_lock: tokio::sync::Mutex::new(()),
            submit_lock: tokio::sync::Mutex::new(()),
            coi_seq: AtomicI64::new(now_ms().max(1)),
            ws_tx_seq: AtomicU64::new(1),
            priv_ws_tx: Arc::new(RwLock::new(None)),
            pending_sendtx: Arc::new(Mutex::new(HashMap::new())),
            pending_orders: Arc::new(Mutex::new(HashMap::new())),
            terminal_cache: Arc::new(Mutex::new(HashMap::new())),
            ws_sub_pacer: Arc::new(tokio::sync::Mutex::new(
                Instant::now() - Duration::from_secs(1),
            )),
            rate_limiter: Arc::new(LighterRateLimiter::new(rpm_hard, rpm_hedge_reserve)),
        }
    }

    /// Global per-adapter WS subscribe pacer: enforces >= 90ms between ANY two WS `subscribe`
    /// frames across all public & private shards (<= ~11 msgs/s total), completely avoiding
    /// Lighter's `30009 Too Many Websocket Messages!` rate limit while never blocking `read.next()`.
    async fn pace_ws_subscribe(&self) {
        const MIN_SUB_INTERVAL: Duration = Duration::from_millis(90);
        let mut last = self.ws_sub_pacer.lock().await;
        let now = Instant::now();
        if *last > now {
            tokio::time::sleep(*last - now).await;
            *last = Instant::now() + MIN_SUB_INTERVAL;
            return;
        }
        let elapsed = now.duration_since(*last);
        if elapsed < MIN_SUB_INTERVAL {
            tokio::time::sleep(MIN_SUB_INTERVAL - elapsed).await;
        }
        *last = Instant::now();
    }

    async fn backoff_ws_subscribe(&self, extra: Duration) {
        let mut last = self.ws_sub_pacer.lock().await;
        let target = Instant::now() + extra;
        if *last < target {
            *last = target;
        }
    }

    async fn fetch_account_fee_bps(&self) -> Option<(f64, f64)> {
        let signer = self.signer.as_ref()?;
        let auth = match signer.create_auth_token(300).await {
            Ok(t) => t,
            Err(e) => {
                warn!("[{}] accountLimits auth token failed: {}", self.venue, e);
                return None;
            }
        };
        let resp = match self
            .http
            .get(format!("{}/api/v1/accountLimits", self.rest_url))
            .query(&[("account_index", signer.account_index.to_string())])
            .header("Authorization", auth)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                warn!("[{}] accountLimits request failed: {}", self.venue, e);
                return None;
            }
        };
        if !resp.status().is_success() {
            warn!(
                "[{}] accountLimits HTTP {} — falling back to orderBooks fee",
                self.venue,
                resp.status()
            );
            return None;
        }
        let body: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                warn!("[{}] accountLimits JSON parse failed: {}", self.venue, e);
                return None;
            }
        };
        let (maker_bps, taker_bps, tier) = parse_account_fee_bps(&body)?;
        info!(
            "[{}] account fee tier={} maker={:.2}bp taker={:.2}bp",
            self.venue, tier, maker_bps, taker_bps
        );
        Some((maker_bps, taker_bps))
    }

    async fn fetch_market_imf_map(&self) -> HashMap<i64, f64> {
        let resp = match self
            .http
            .get(format!("{}/api/v1/orderBookDetails", self.rest_url))
            .send()
            .await
        {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                warn!(
                    "[{}] orderBookDetails HTTP {} — using conservative fallback leverage",
                    self.venue,
                    r.status()
                );
                return HashMap::new();
            }
            Err(e) => {
                warn!(
                    "[{}] orderBookDetails failed: {} — using conservative fallback leverage",
                    self.venue, e
                );
                return HashMap::new();
            }
        };
        let Ok(body) = resp.json::<Value>().await else {
            return HashMap::new();
        };
        parse_lighter_imf_map(&body)
    }

    pub async fn load_markets(&self, symbols: &[(String, Option<String>)]) -> Result<Vec<String>> {
        if symbols.is_empty() {
            return Ok(Vec::new());
        }
        let (acct_maker_bps, acct_taker_bps) = self.fetch_account_fee_bps().await.unwrap_or((0.0, 0.0));
        let imf_by_mid = self.fetch_market_imf_map().await;
        let body: Value = self
            .http
            .get(format!("{}/api/v1/orderBooks", self.rest_url))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let obs = body
            .get("order_books")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow!("[{}] orderBooks missing", self.venue))?;

        let mut loaded = Vec::new();
        for (sym, ov) in symbols {
            let want = ov
                .as_deref()
                .map(|s| s.to_uppercase())
                .unwrap_or_else(|| {
                    lighter_native_alias(sym)
                        .map(|s| s.to_string())
                        .unwrap_or_else(|| sym.to_uppercase())
                });
            let found = obs.iter().find(|ob| {
                ob.get("status").and_then(|s| s.as_str()) == Some("active")
                    && ob.get("market_type").and_then(|s| s.as_str()).unwrap_or("perp") == "perp"
                    && ob
                        .get("symbol")
                        .and_then(|s| s.as_str())
                        .map(|s| s.eq_ignore_ascii_case(&want))
                        .unwrap_or(false)
            });
            if let Some(ob) = found {
                let mid = ob["market_id"].as_i64().unwrap_or(-1);
                if mid < 0 || mid == 255 {
                    warn!(
                        "[{}] skipping {} (invalid/nil market_id={})",
                        self.venue, sym, mid
                    );
                    continue;
                }
                let px_dec = ob["supported_price_decimals"].as_u64().unwrap_or(2) as u32;
                let sz_dec = ob["supported_size_decimals"].as_u64().unwrap_or(4) as u32;
                let min_base = ob["min_base_amount"]
                    .as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(10f64.powi(-(sz_dec as i32)));
                let min_quote = ob["min_quote_amount"]
                    .as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(10.0);
                let taker_fee = (ob["taker_fee"]
                    .as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0)
                    * 1e4)
                    .max(acct_taker_bps);
                let maker_fee = (ob["maker_fee"]
                    .as_str()
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0)
                    * 1e4)
                    .max(acct_maker_bps);

                // Lighter orderBookDetails reports default_initial_margin_fraction in 1e-4 units
                // (e.g. 5000 = 50% IMR / 2x on Lighter-RH, 3333 = 33.3% / 3x for CASHCAT on Lighter-Main).
                let max_leverage = imf_by_mid
                    .get(&mid)
                    .copied()
                    .filter(|&imf| imf > 0.0 && imf.is_finite())
                    .map(|imf| (10_000.0 / imf).max(1.0))
                    .unwrap_or_else(|| {
                        if self.venue == VenueId::LighterRh {
                            2.0
                        } else {
                            5.0
                        }
                    });

                let spec = InstrumentSpec {
                    venue: self.venue,
                    symbol: sym.clone(),
                    venue_symbol: want.clone(),
                    market_id: mid,
                    price_decimals: px_dec,
                    size_decimals: sz_dec,
                    tick_size: 10f64.powi(-(px_dec as i32)),
                    step_size: 10f64.powi(-(sz_dec as i32)),
                    min_base,
                    min_notional: min_quote,
                    maker_fee_bps: maker_fee,
                    taker_fee_bps: taker_fee,
                    max_leverage,
                    use_hl_sigfig: false,
                    tick_tiers: Vec::new(),
                };
                self.specs
                    .write()
                    .insert((self.venue, sym.clone()), spec);
                self.books
                    .write()
                    .entry((self.venue, sym.clone()))
                    .or_insert_with(OrderBook::new);
                self.id_to_sym.write().insert(mid, sym.clone());
                self.sym_to_id.write().insert(sym.clone(), mid);
                info!(
                    "[{}] loaded {} -> {} market_id={} px_dec={} sz_dec={} min_base={} min_ntl=${} fee={}/{}bp max_lev={:.1}x",
                    self.venue, sym, want, mid, px_dec, sz_dec, min_base, min_quote, maker_fee, taker_fee, max_leverage
                );
                loaded.push(sym.clone());
            } else {
                warn!("[{}] symbol {} not found active", self.venue, sym);
            }
        }
        Ok(loaded)
    }

    pub async fn refresh_nonce(&self) -> Result<i64> {
        let signer = self.signer.as_ref().ok_or_else(|| anyhow!("no signer"))?;
        let _guard = self.nonce_refresh_lock.lock().await;
        let body: Value = self
            .http
            .get(format!("{}/api/v1/nextNonce", self.rest_url))
            .query(&[
                ("account_index", signer.account_index.to_string()),
                ("api_key_index", signer.api_key_index.to_string()),
            ])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let next = body
            .get("nonce")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| anyhow!("nextNonce response missing nonce: {}", body))?;
        let prev = self.nonce.swap(next, Ordering::SeqCst);
        let was_init = self.nonce_init.swap(true, Ordering::SeqCst);
        self.nonce_synced_us.store(now_us(), Ordering::Release);
        if !was_init || prev != next {
            info!("[{}] nonce synced -> {}", self.venue, next);
        } else {
            debug!("[{}] nonce warm ({})", self.venue, next);
        }
        Ok(next)
    }

    async fn alloc_nonce(&self) -> Result<i64> {
        if !self.nonce_init.load(Ordering::Acquire) {
            self.refresh_nonce().await?;
        }
        Ok(self.nonce.fetch_add(1, Ordering::SeqCst))
    }

    pub fn spawn_tasks(
        self: &Arc<Self>,
        market_tx: mpsc::UnboundedSender<MarketEvent>,
        private_tx: Option<mpsc::UnboundedSender<PrivateEvent>>,
        funding_poll_sec: u64,
        shutdown: watch::Receiver<bool>,
    ) {
        self.spawn_public_ws(market_tx.clone(), shutdown.clone());
        self.spawn_funding_poller(market_tx, funding_poll_sec, shutdown.clone());
        if let (Some(_), Some(ptx)) = (&self.signer, private_tx) {
            self.spawn_private_ws(ptx, shutdown);
        }
    }

    fn parse_funding_rates_payload(
        &self,
        body: &Value,
        ts_us: i64,
        market_tx: &mpsc::UnboundedSender<MarketEvent>,
    ) -> usize {
        let Some(arr) = body.get("funding_rates").and_then(|v| v.as_array()) else {
            return 0;
        };
        let id_map = self.id_to_sym.read().clone();
        let mut emitted = 0usize;
        for row in arr {
            if row.get("exchange").and_then(|v| v.as_str()) != Some("lighter") {
                continue;
            }
            let Some(mid) = row.get("market_id").and_then(|v| v.as_i64()) else {
                continue;
            };
            let Some(sym) = id_map.get(&mid) else {
                continue;
            };
            let Some(rate_8h) = row
                .get("rate")
                .and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok())))
            else {
                continue;
            };
            if !rate_8h.is_finite() {
                continue;
            }
            // Lighter `/api/v1/funding-rates` reports 8-hour funding fractions; divide by 8 for hourly parity with Arcus/HL.
            let hourly_rate = rate_8h / 8.0;
            let _ = market_tx.send(MarketEvent::Funding(FundingUpdate {
                venue: self.venue,
                symbol: sym.clone(),
                hourly_rate,
                mark_px: None,
                recv_ts_us: ts_us,
            }));
            emitted += 1;
        }
        emitted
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
            let mut logged_init = false;
            loop {
                tokio::select! {
                    _ = iv.tick() => {
                        if let Ok(resp) = this
                            .http
                            .get(format!("{}/api/v1/funding-rates", this.rest_url))
                            .send()
                            .await
                        {
                            if let Ok(body) = resp.json::<Value>().await {
                                let n = this.parse_funding_rates_payload(&body, now_us(), &market_tx);
                                if !logged_init && n > 0 {
                                    logged_init = true;
                                    info!("[{}] hourly funding feed active ({} markets)", this.venue, n);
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

    fn spawn_public_ws(
        self: &Arc<Self>,
        market_tx: mpsc::UnboundedSender<MarketEvent>,
        shutdown: watch::Receiver<bool>,
    ) {
        let mut all_ids: Vec<i64> = self.sym_to_id.read().values().copied().collect();
        all_ids.sort_unstable();
        all_ids.dedup();
        let shards: Vec<Vec<i64>> = if all_ids.is_empty() {
            vec![Vec::new()]
        } else {
            all_ids
                .chunks(LIGHTER_WS_SHARD_MAX_MARKETS)
                .map(|c| c.to_vec())
                .collect()
        };
        let num_shards = shards.len();
        for (shard_idx, shard_ids) in shards.into_iter().enumerate() {
            let this = Arc::clone(self);
            let market_tx = market_tx.clone();
            let mut shutdown = shutdown.clone();
            let is_primary = shard_idx == 0;
            tokio::spawn(async move {
                let mut backoff_ms = 500u64;
                let shard_syms = |this: &Arc<Self>, ids: &[i64]| -> Vec<String> {
                    let map = this.id_to_sym.read();
                    ids.iter().filter_map(|id| map.get(id).cloned()).collect()
                };
                while !*shutdown.borrow() {
                    match tokio_tungstenite::connect_async(&this.ws_url).await {
                        Ok((ws_stream, _)) => {
                            backoff_ms = 500;
                            info!(
                                "[{}] public WS shard {}/{} connected ({} markets)",
                                this.venue,
                                shard_idx + 1,
                                num_shards,
                                shard_ids.len()
                            );
                            let (mut ws_sink, mut read) = ws_stream.split();
                            let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
                            let (pong_tx, mut pong_rx) = mpsc::unbounded_channel::<Vec<u8>>();
                            let writer = tokio::spawn(async move {
                                let mut ping_iv = tokio::time::interval(Duration::from_secs(15));
                                ping_iv.tick().await;
                                loop {
                                    tokio::select! {
                                        maybe_txt = out_rx.recv() => {
                                            match maybe_txt {
                                                Some(txt) => {
                                                    if ws_sink.send(Message::Text(txt)).await.is_err() {
                                                        break;
                                                    }
                                                }
                                                None => break,
                                            }
                                        }
                                        maybe_pong = pong_rx.recv() => {
                                            if let Some(p) = maybe_pong {
                                                if ws_sink.send(Message::Pong(p)).await.is_err() {
                                                    break;
                                                }
                                            }
                                        }
                                        _ = ping_iv.tick() => {
                                            if ws_sink.send(Message::Ping(vec![])).await.is_err() {
                                                break;
                                            }
                                        }
                                    }
                                }
                            });

                            let mut nonces: HashMap<i64, (Option<i64>, bool)> = HashMap::new();
                            let mut connected_at: Option<Instant> = None;
                            let mut resub_attempts: HashMap<i64, u8> = HashMap::new();
                            let mut sub_task: Option<tokio::task::JoinHandle<()>> = None;

                            {
                                let syms = shard_syms(&this, &shard_ids);
                                let mut books = this.books.write();
                                for sym in syms {
                                    if let Some(b) = books.get_mut(&(this.venue, sym)) {
                                        b.clear();
                                    }
                                }
                            }

                            let mut watchdog_iv = tokio::time::interval(Duration::from_secs(20));
                            watchdog_iv.tick().await;
                            loop {
                                tokio::select! {
                                    _ = shutdown.changed() => {
                                        if *shutdown.borrow() { break; }
                                    }
                                    _ = watchdog_iv.tick() => {
                                        // Wait >= 30s after connected so paced cross-shard subscriptions (~11.5s) finish first!
                                        if connected_at.map(|t| t.elapsed() >= Duration::from_secs(30)).unwrap_or(false) {
                                            let blind: Vec<(i64, String)> = {
                                                let map = this.id_to_sym.read();
                                                let books = this.books.read();
                                                shard_ids
                                                    .iter()
                                                    .filter_map(|&mid| {
                                                        let sym = map.get(&mid)?;
                                                        let has_bbo = books
                                                            .get(&(this.venue, sym.clone()))
                                                            .and_then(|b| b.bbo())
                                                            .is_some();
                                                        if has_bbo { None } else { Some((mid, sym.clone())) }
                                                    })
                                                    .collect()
                                            };
                                            if !blind.is_empty() {
                                                let half_blind = shard_ids.len() >= 4 && blind.len() * 2 >= shard_ids.len();
                                                let all_retried = blind.iter().all(|(mid, _)| resub_attempts.get(mid).copied().unwrap_or(0) >= 1);
                                                if half_blind && all_retried {
                                                    warn!(
                                                        "[{}] public WS shard {}/{} still {}/{} markets blind after resubscribe — forcing reconnect",
                                                        this.venue, shard_idx + 1, num_shards, blind.len(), shard_ids.len()
                                                    );
                                                    break;
                                                }
                                                let to_resub: Vec<(i64, String)> = blind
                                                    .into_iter()
                                                    .filter(|(mid, _)| resub_attempts.get(mid).copied().unwrap_or(0) < 2)
                                                    .collect();
                                                if !to_resub.is_empty() {
                                                    let sample: Vec<&str> = to_resub.iter().take(6).map(|(_, s)| s.as_str()).collect();
                                                    warn!(
                                                        "[{}] public WS shard {}/{} blind-book watchdog: {} markets missing BBO ({:?}) — resubscribing",
                                                        this.venue, shard_idx + 1, num_shards, to_resub.len(), sample
                                                    );
                                                    let mut mids_resub = Vec::with_capacity(to_resub.len());
                                                    for (mid, _) in to_resub {
                                                        *resub_attempts.entry(mid).or_insert(0) += 1;
                                                        mids_resub.push(mid);
                                                    }
                                                    let this_sub = Arc::clone(&this);
                                                    let tx_sub = out_tx.clone();
                                                    tokio::spawn(async move {
                                                        for mid in mids_resub {
                                                            this_sub.pace_ws_subscribe().await;
                                                            let sub = json!({
                                                                "type": "subscribe",
                                                                "channel": format!("order_book/{mid}")
                                                            });
                                                            if tx_sub.send(sub.to_string()).is_err() {
                                                                break;
                                                            }
                                                        }
                                                    });
                                                }
                                            }
                                        }
                                    }
                                    frame = read.next() => {
                                        match frame {
                                            Some(Ok(Message::Text(txt))) => {
                                                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                                    if let Some(err_obj) = v.get("error") {
                                                        warn!(
                                                            "[{}] public WS shard {}/{} server error: {}",
                                                            this.venue, shard_idx + 1, num_shards, err_obj
                                                        );
                                                        if err_obj.get("code").and_then(|c| c.as_i64()) == Some(30009) {
                                                            this.backoff_ws_subscribe(Duration::from_secs(3)).await;
                                                        }
                                                        continue;
                                                    }
                                                    let t = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                                                    match t {
                                                        "connected" => {
                                                            connected_at = Some(Instant::now());
                                                            resub_attempts.clear();
                                                            if let Some(h) = sub_task.take() {
                                                                h.abort();
                                                            }
                                                            let this_sub = Arc::clone(&this);
                                                            let tx_sub = out_tx.clone();
                                                            let ids_sub = shard_ids.clone();
                                                            sub_task = Some(tokio::spawn(async move {
                                                                for mid in ids_sub {
                                                                    this_sub.pace_ws_subscribe().await;
                                                                    let sub = json!({
                                                                        "type": "subscribe",
                                                                        "channel": format!("order_book/{mid}")
                                                                    });
                                                                    if tx_sub.send(sub.to_string()).is_err() {
                                                                        break;
                                                                    }
                                                                }
                                                            }));
                                                            if is_primary {
                                                                this.public_ready.store(true, Ordering::SeqCst);
                                                                let _ = market_tx.send(MarketEvent::StreamUp(this.venue));
                                                            }
                                                        }
                                                        "ping" => {
                                                            let _ = out_tx.send(r#"{"type":"pong"}"#.into());
                                                            let syms = shard_syms(&this, &shard_ids);
                                                            let mut books = this.books.write();
                                                            for sym in syms {
                                                                if let Some(b) = books.get_mut(&(this.venue, sym)) {
                                                                    b.touch();
                                                                }
                                                            }
                                                        }
                                                        "subscribed/order_book" => {
                                                            this.handle_book_msg(&v, true, &mut nonces, &market_tx);
                                                        }
                                                        "update/order_book" => {
                                                            if let Some(resub_mid) = this.handle_book_msg(&v, false, &mut nonces, &market_tx) {
                                                                warn!("[{}] diff gap on market_id={} — resubscribing", this.venue, resub_mid);
                                                                let this_sub = Arc::clone(&this);
                                                                let tx_sub = out_tx.clone();
                                                                tokio::spawn(async move {
                                                                    this_sub.pace_ws_subscribe().await;
                                                                    let _ = tx_sub.send(json!({"type":"unsubscribe","channel":format!("order_book/{resub_mid}")}).to_string());
                                                                    this_sub.pace_ws_subscribe().await;
                                                                    let _ = tx_sub.send(json!({"type":"subscribe","channel":format!("order_book/{resub_mid}")}).to_string());
                                                                });
                                                            }
                                                        }
                                                        _ => {}
                                                    }
                                                }
                                            }
                                            Some(Ok(Message::Ping(p))) => {
                                                let _ = pong_tx.send(p);
                                            }
                                            Some(Ok(Message::Pong(_))) => {
                                                let syms = shard_syms(&this, &shard_ids);
                                                let mut books = this.books.write();
                                                for sym in syms {
                                                    if let Some(b) = books.get_mut(&(this.venue, sym)) {
                                                        b.touch();
                                                    }
                                                }
                                            }
                                            Some(Ok(Message::Close(_))) | None => break,
                                            Some(Err(e)) => {
                                                warn!(
                                                    "[{}] public WS shard {}/{} error: {}",
                                                    this.venue,
                                                    shard_idx + 1,
                                                    num_shards,
                                                    e
                                                );
                                                break;
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                            }
                            if let Some(h) = sub_task.take() {
                                h.abort();
                            }
                            writer.abort();
                            {
                                let syms = shard_syms(&this, &shard_ids);
                                let mut books = this.books.write();
                                for sym in syms {
                                    if let Some(b) = books.get_mut(&(this.venue, sym)) {
                                        b.clear();
                                    }
                                }
                            }
                            if is_primary {
                                this.public_ready.store(false, Ordering::SeqCst);
                                let _ = market_tx.send(MarketEvent::StreamDown(this.venue));
                            }
                        }
                        Err(e) => {
                            warn!(
                                "[{}] public WS shard {}/{} connect err: {} — retry in {}ms",
                                this.venue,
                                shard_idx + 1,
                                num_shards,
                                e,
                                backoff_ms
                            );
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
    }

    /// Returns `Some(market_id)` if a nonce gap was detected and resubscribe is required.
    fn handle_book_msg(
        &self,
        msg: &Value,
        is_snapshot: bool,
        nonces: &mut HashMap<i64, (Option<i64>, bool)>,
        market_tx: &mpsc::UnboundedSender<MarketEvent>,
    ) -> Option<i64> {
        let ch = msg.get("channel").and_then(|v| v.as_str())?;
        let mid: i64 = ch
            .rsplit([':', '/'])
            .next()
            .and_then(|s| s.parse().ok())?;
        let sym = self.id_to_sym.read().get(&mid).cloned()?;
        let ob = msg.get("order_book")?;
        let parse_side = |key: &str| -> Vec<(f64, f64)> {
            ob.get(key)
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| {
                            let px = x.get("price")?.as_str()?.parse::<f64>().ok()?;
                            let sz = x.get("size")?.as_str()?.parse::<f64>().ok()?;
                            Some((px, sz))
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let recv_ts = now_us();

        if is_snapshot {
            let n = ob.get("nonce").and_then(|v| v.as_i64());
            nonces.insert(mid, (n, true));
            let bids = parse_side("bids");
            let asks = parse_side("asks");
            {
                let mut books = self.books.write();
                if let Some(b) = books.get_mut(&(self.venue, sym.clone())) {
                    b.apply_snapshot(bids, asks, n.unwrap_or(0) as u64);
                }
            }
            let _ = market_tx.send(MarketEvent::BookUpdated {
                venue: self.venue,
                symbol: sym,
                recv_ts_us: recv_ts,
            });
            return None;
        }

        let (prev, synced) = nonces.get(&mid).copied().unwrap_or((None, false));
        if !synced {
            return None;
        }
        let begin = ob.get("begin_nonce").and_then(|v| v.as_i64());
        let end = ob.get("nonce").and_then(|v| v.as_i64());
        if let (Some(p), Some(b)) = (prev, begin) {
            if b > p + 1 {
                nonces.insert(mid, (None, false));
                if let Some(bk) = self.books.write().get_mut(&(self.venue, sym)) {
                    bk.clear();
                }
                return Some(mid);
            }
        }
        if let Some(e) = end {
            nonces.insert(mid, (Some(e), true));
        }
        let bids = parse_side("bids");
        let asks = parse_side("asks");
        let mut crossed = false;
        {
            let mut books = self.books.write();
            if let Some(b) = books.get_mut(&(self.venue, sym.clone())) {
                b.apply_delta(bids, asks, end.unwrap_or(0) as u64);
                if b.is_crossed() {
                    warn!(
                        "[{}] crossed book on {} (bid={:?} ask={:?}) — resubscribing",
                        self.venue,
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
            nonces.insert(mid, (None, false));
            let _ = market_tx.send(MarketEvent::BookUpdated {
                venue: self.venue,
                symbol: sym,
                recv_ts_us: recv_ts,
            });
            return Some(mid);
        }
        let _ = market_tx.send(MarketEvent::BookUpdated {
            venue: self.venue,
            symbol: sym,
            recv_ts_us: recv_ts,
        });
        None
    }

    fn spawn_private_ws(
        self: &Arc<Self>,
        private_tx: mpsc::UnboundedSender<PrivateEvent>,
        shutdown: watch::Receiver<bool>,
    ) {
        // Use Lighter's unified `account_all_orders/{account_index}` channel (1 single channel on 1 WS
        // instead of 126 per-market `account_orders` channels across 3 sockets!). This cuts boot WS
        // subscribes from 252 -> 127 on lighter-main, staying cleanly under Lighter's 200 msgs/min cap!
        let this = Arc::clone(self);
        let mut shutdown = shutdown;
        tokio::spawn(async move {
            let mut backoff_ms = 500u64;
            while !*shutdown.borrow() {
                let signer = match &this.signer {
                    Some(s) => Arc::clone(s),
                    None => return,
                };
                let auth_token = match signer.create_auth_token(3600).await {
                    Ok(t) => t,
                    Err(e) => {
                        warn!("[{}] create_auth_token failed: {}", this.venue, e);
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                };
                match tokio_tungstenite::connect_async(&this.ws_url).await {
                    Ok((ws_stream, _)) => {
                        backoff_ms = 500;
                        let connected_at = Instant::now();
                        let mut last_rx = Instant::now();
                        let mut planned_refresh = false;
                        info!(
                            "[{}] private WS connected (account_all_orders/{})",
                            this.venue, signer.account_index
                        );
                        let (mut ws_sink, mut ws_read) = ws_stream.split();
                        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
                        let (pong_tx, mut pong_rx) = mpsc::unbounded_channel::<Vec<u8>>();
                        *this.priv_ws_tx.write() = Some(out_tx.clone());

                        // Keep the private WS alive with 15s WS Ping frames (Lighter drops idle sockets at 120s).
                        let writer = tokio::spawn(async move {
                            let mut ping_iv = tokio::time::interval(Duration::from_secs(15));
                            ping_iv.tick().await;
                            loop {
                                tokio::select! {
                                    maybe_txt = out_rx.recv() => {
                                        match maybe_txt {
                                            Some(txt) => {
                                                if ws_sink.send(Message::Text(txt)).await.is_err() {
                                                    break;
                                                }
                                            }
                                            None => break,
                                        }
                                    }
                                    maybe_pong = pong_rx.recv() => {
                                        if let Some(p) = maybe_pong {
                                            if ws_sink.send(Message::Pong(p)).await.is_err() {
                                                break;
                                            }
                                        }
                                    }
                                    _ = ping_iv.tick() => {
                                        if ws_sink.send(Message::Ping(vec![])).await.is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                        });

                        let mut refresh_iv = tokio::time::interval(Duration::from_secs(15));
                        refresh_iv.tick().await;
                        loop {
                            tokio::select! {
                                _ = shutdown.changed() => {
                                    if *shutdown.borrow() { break; }
                                }
                                _ = refresh_iv.tick() => {
                                    if last_rx.elapsed() > Duration::from_secs(45) {
                                        warn!(
                                            "[{}] private WS ping timeout (>45s silent) — reconnecting",
                                            this.venue
                                        );
                                        break;
                                    }
                                    if connected_at.elapsed() >= Duration::from_secs(AUTH_REFRESH_SEC)
                                        && this.pending_orders.lock().is_empty()
                                    {
                                        info!("[{}] refreshing private WS auth token", this.venue);
                                        planned_refresh = true;
                                        break;
                                    }
                                }
                                frame = ws_read.next() => {
                                    match frame {
                                        Some(Ok(Message::Text(txt))) => {
                                            last_rx = Instant::now();
                                            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                                if let Some(err_obj) = v.get("error") {
                                                    // Still route jsonapi/sendtx error replies by id first!
                                                    if let Some(id) = v.get("id").and_then(|x| x.as_str()) {
                                                        if let Some(tx) = this.pending_sendtx.lock().remove(id) {
                                                            let _ = tx.send(v);
                                                            continue;
                                                        }
                                                    }
                                                    warn!("[{}] private WS server error: {}", this.venue, err_obj);
                                                    continue;
                                                }
                                                let t = v.get("type").and_then(|x| x.as_str()).unwrap_or("");
                                                match t {
                                                    "connected" => {
                                                        let sub = json!({
                                                            "type": "subscribe",
                                                            "channel": format!("account_all_orders/{}", signer.account_index),
                                                            "auth": auth_token
                                                        });
                                                        let _ = out_tx.send(sub.to_string());
                                                    }
                                                    "ping" => {
                                                        let _ = out_tx.send(r#"{"type":"pong"}"#.into());
                                                    }
                                                    "subscribed/account_all_orders"
                                                    | "update/account_all_orders"
                                                    | "subscribed/account_orders"
                                                    | "update/account_orders" => {
                                                        if !this.private_ready.swap(true, Ordering::SeqCst) {
                                                            info!("[{}] account_all_orders stream ready", this.venue);
                                                            let _ = private_tx.send(PrivateEvent::StreamReady(this.venue));
                                                        }
                                                        this.handle_account_orders(&v, &private_tx);
                                                    }
                                                    _ => {
                                                        // Route jsonapi/sendtx responses by id
                                                        if let Some(id) = v.get("id").and_then(|x| x.as_str()) {
                                                            if let Some(tx) = this.pending_sendtx.lock().remove(id) {
                                                                let _ = tx.send(v);
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        Some(Ok(Message::Ping(p))) => {
                                            last_rx = Instant::now();
                                            let _ = pong_tx.send(p);
                                        }
                                        Some(Ok(Message::Pong(_))) => {
                                            last_rx = Instant::now();
                                        }
                                        Some(Ok(Message::Close(_))) | None => break,
                                        Some(Err(e)) => {
                                            warn!("[{}] private WS err: {}", this.venue, e);
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        writer.abort();
                        *this.priv_ws_tx.write() = None;
                        this.private_ready.store(false, Ordering::SeqCst);
                        this.pending_sendtx.lock().clear();
                        if planned_refresh && !*shutdown.borrow() {
                            // Planned 50-minute auth-token rotation with zero pending orders (~30ms reconnect):
                            // do NOT emit StreamDown or fire Level-3 emergency cancel across unrelated venues!
                            continue;
                        }
                        let _ = private_tx.send(PrivateEvent::StreamDown(this.venue));
                    }
                    Err(e) => {
                        warn!(
                            "[{}] private WS connect err: {} — retry in {}ms",
                            this.venue, e, backoff_ms
                        );
                        let _ = private_tx.send(PrivateEvent::StreamDown(this.venue));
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

    fn handle_account_orders(&self, msg: &Value, private_tx: &mpsc::UnboundedSender<PrivateEvent>) {
        let recv_ts = now_us();
        let orders_map = match msg.get("orders").and_then(|o| o.as_object()) {
            Some(m) => m,
            None => return,
        };
        for list_val in orders_map.values() {
            let list = match list_val.as_array() {
                Some(a) => a,
                None => continue,
            };
            for o in list {
                let status = o.get("status").and_then(|s| s.as_str()).unwrap_or("");
                if matches!(status, "in-progress" | "pending" | "open") {
                    continue;
                }
                let coi = match o
                    .get("client_order_index")
                    .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
                {
                    Some(c) => c,
                    None => continue,
                };
                let fb = o
                    .get("filled_base_amount")
                    .and_then(|v| v.as_str().and_then(|s| s.parse::<f64>().ok()).or_else(|| v.as_f64()))
                    .unwrap_or(0.0);
                let fq = o
                    .get("filled_quote_amount")
                    .and_then(|v| v.as_str().and_then(|s| s.parse::<f64>().ok()).or_else(|| v.as_f64()))
                    .unwrap_or(0.0);
                let avg = if fb > 1e-12 { Some(fq / fb) } else { None };
                let info = TerminalOrderInfo {
                    status: status.to_string(),
                    filled_base: fb,
                    avg_px: avg,
                    recv_ts_us: recv_ts,
                };
                {
                    let mut cache = self.terminal_cache.lock();
                    if cache.len() > 512 {
                        cache.clear();
                    }
                    cache.insert(coi, info.clone());
                }
                if let Some(tx) = self.pending_orders.lock().remove(&coi) {
                    let _ = tx.send(info.clone());
                }
                // Emit OrderUpdateEvent for telemetry/OMS awareness (supports both market_index and market_id)
                let mid = o
                    .get("market_index")
                    .or_else(|| o.get("market_id"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(-1);
                if let Some(sym) = self.id_to_sym.read().get(&mid).cloned() {
                    let is_ask = o.get("is_ask").and_then(|v| v.as_bool()).unwrap_or(false);
                    let _ = private_tx.send(PrivateEvent::OrderUpdate(OrderUpdateEvent {
                        venue: self.venue,
                        symbol: sym,
                        order_id: o
                            .get("order_index")
                            .map(|x| x.to_string())
                            .unwrap_or_else(|| coi.to_string()),
                        client_order_id: coi.to_string(),
                        side: if is_ask { Side::Sell } else { Side::Buy },
                        status: if fb > 0.0 {
                            OrderStatus::Filled
                        } else {
                            OrderStatus::Canceled
                        },
                        price: avg.unwrap_or(0.0),
                        orig_qty: fb,
                        filled_qty: fb,
                        avg_px: avg,
                        reason: Some(status.to_string()),
                        recv_ts_us: recv_ts,
                    }));
                }
            }
        }
    }

    async fn submit_signed_tx(&self, tx_type: u8, tx_info: &str) -> Result<Value> {
        // 1. Try WS `jsonapi/sendtx` first (lowest latency)
        let maybe_ws_tx = self.priv_ws_tx.read().clone();
        if let Some(ws_tx) = maybe_ws_tx {
            if let Ok(parsed_info) = serde_json::from_str::<Value>(tx_info) {
                let req_id = format!("tx-{}", self.ws_tx_seq.fetch_add(1, Ordering::Relaxed));
                let (ack_tx, ack_rx) = oneshot::channel();
                self.pending_sendtx.lock().insert(req_id.clone(), ack_tx);
                let frame = json!({
                    "type": "jsonapi/sendtx",
                    "data": {
                        "id": req_id,
                        "tx_type": tx_type,
                        "tx_info": parsed_info,
                    }
                });
                if ws_tx.send(frame.to_string()).is_ok() {
                    match tokio::time::timeout(Duration::from_millis(1200), ack_rx).await {
                        Ok(Ok(val)) => {
                            // Verify WS sendtx understood it (no unsupported-type error)
                            if val.get("code").and_then(|c| c.as_i64()) == Some(200)
                                || val.get("tx_hash").is_some()
                            {
                                return Ok(val);
                            }
                            let err_code = val
                                .get("error")
                                .and_then(|e| e.get("code"))
                                .and_then(|c| c.as_i64())
                                .or_else(|| val.get("code").and_then(|c| c.as_i64()));
                            if err_code == Some(NONCE_ERROR_CODE) {
                                return Ok(val);
                            }
                            debug!("[{}] WS sendtx non-200 ({}) — falling back to REST", self.venue, val);
                        }
                        _ => {
                            self.pending_sendtx.lock().remove(&req_id);
                        }
                    }
                } else {
                    self.pending_sendtx.lock().remove(&req_id);
                }
            }
        }

        // 2. Fallback: warm HTTP POST /api/v1/sendTx (form-urlencoded)
        let resp = self
            .http
            .post(format!("{}/api/v1/sendTx", self.rest_url))
            .form(&[
                ("tx_type", tx_type.to_string()),
                ("tx_info", tx_info.to_string()),
                ("price_protection", "true".to_string()),
            ])
            .send()
            .await?;
        let st = resp.status().as_u16();
        let txt = resp.text().await?;
        if st == 429 {
            return Err(anyhow!("RATE_LIMITED: HTTP 429 {}", txt));
        }
        let val = serde_json::from_str::<Value>(&txt).unwrap_or_else(|_| json!({"code": st, "message": txt}));
        Ok(val)
    }

    fn watch_coi(&self, coi: i64) -> oneshot::Receiver<TerminalOrderInfo> {
        let (tx, rx) = oneshot::channel();
        if let Some(done) = self.terminal_cache.lock().remove(&coi) {
            let _ = tx.send(done);
            return rx;
        }
        self.pending_orders.lock().insert(coi, tx);
        rx
    }
}

#[async_trait]
impl ExchangeAdapter for LighterRhAdapter {
    fn venue_id(&self) -> VenueId {
        self.venue
    }

    fn supports_maker(&self) -> bool {
        // Lighter-RH is dedicated to 0-fee taker hedging (40/min limit protects against high-freq requoting)
        false
    }

    fn is_ready_to_trade(&self) -> bool {
        self.signer.is_some()
            && self.public_ready.load(Ordering::Relaxed)
            && self.private_ready.load(Ordering::Relaxed)
    }

    fn rate_limit_remaining(&self) -> usize {
        self.rate_limiter.remaining()
    }

    fn rate_limit_hedge_ok(&self) -> bool {
        self.rate_limiter.can_open_upstream()
    }

    async fn place_maker_alo(&self, req: MakerOrderReq) -> SubmitOutcome {
        SubmitOutcome {
            status: OrderStatus::Rejected,
            order_id: None,
            client_order_id: req.client_order_id,
            filled_qty: 0.0,
            avg_px: None,
            rate_limited: false,
            err: Some("Lighter-RH reserved for 0-fee taker hedging".into()),
            rtt_us: 0,
        }
    }

    async fn modify_maker(&self, req: ModifyOrderReq) -> SubmitOutcome {
        SubmitOutcome {
            status: OrderStatus::Rejected,
            order_id: None,
            client_order_id: req.new_client_order_id,
            filled_qty: 0.0,
            avg_px: None,
            rate_limited: false,
            err: Some("Lighter-RH reserved for 0-fee taker hedging".into()),
            rtt_us: 0,
        }
    }

    async fn cancel_order(&self, _symbol: &str, _order_id: &str, _client_order_id: &str) -> Result<(), String> {
        Ok(())
    }

    async fn cancel_all(&self, symbol: Option<&str>) -> Result<(), String> {
        let signer = self.signer.as_ref().ok_or_else(|| "no signer".to_string())?;
        let mid = match symbol {
            Some(s) => self
                .specs
                .read()
                .get(&(self.venue, s.to_string()))
                .map(|sp| sp.market_id)
                .unwrap_or(255),
            None => 255,
        };
        let nonce = self.alloc_nonce().await.map_err(|e| e.to_string())?;
        let signed = signer
            .sign_cancel_all(mid, nonce)
            .await
            .map_err(|e| e.to_string())?;
        let _ = self
            .submit_signed_tx(signed.tx_type, &signed.tx_info)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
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
        if !self.rate_limiter.try_acquire(req.is_hedge_priority) {
            return TakerOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: true,
                margin_rejected: false,
                unresolved: false,
                err: Some("RATE_LIMITED: local 40/min budget reached".into()),
                send_ts_us: send_ts,
                ack_ts_us: now_us(),
                fill_ts_us: now_us(),
            };
        }
        let spec = match self.specs.read().get(&(self.venue, req.symbol.clone())).cloned() {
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
        let qty = spec.floor_qty(req.qty);
        let limit_px = spec.round_price(req.limit_px, is_buy);
        let base_amount = (qty * 10f64.powi(spec.size_decimals as i32)).round() as i64;
        let price_int = (limit_px * 10f64.powi(spec.price_decimals as i32)).round() as i32;
        if base_amount <= 0 || price_int <= 0 {
            return TakerOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                margin_rejected: false,
                unresolved: false,
                err: Some(format!("invalid scaled qty={} px={}", base_amount, price_int)),
                send_ts_us: send_ts,
                ack_ts_us: now_us(),
                fill_ts_us: now_us(),
            };
        }

        let coi = self.coi_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let rx = self.watch_coi(coi);

        // Serialize nonce peek + sign + submit so failed local signing NEVER burns a nonce
        // and concurrent fills NEVER overtake each other's nonces (eliminates 21104 collisions!)
        let mut last_resp: Option<Value> = None;
        let mut send_err: Option<String> = None;
        {
            let _submit_guard = self.submit_lock.lock().await;
            for attempt in 0..2 {
                if !self.nonce_init.load(Ordering::Acquire) {
                    if let Err(e) = self.refresh_nonce().await {
                        send_err = Some(e.to_string());
                        break;
                    }
                }
                let nonce = self.nonce.load(Ordering::SeqCst);
                let signed = match signer
                    .sign_create_order(SignOrderParams {
                        market_index: spec.market_id,
                        client_order_index: coi,
                        base_amount,
                        price: price_int,
                        is_ask: !is_buy,
                        order_type: ORDER_TYPE_MARKET,
                        time_in_force: TIF_IOC,
                        reduce_only: req.reduce_only,
                        order_expiry: DEFAULT_IOC_EXPIRY,
                        nonce,
                    })
                    .await
                {
                    Ok(s) => s,
                    Err(e) => {
                        send_err = Some(e.to_string());
                        break;
                    }
                };

                match self.submit_signed_tx(signed.tx_type, &signed.tx_info).await {
                    Ok(resp) => {
                        let code = resp
                            .get("code")
                            .and_then(|c| c.as_i64())
                            .or_else(|| resp.get("error").and_then(|e| e.get("code")).and_then(|c| c.as_i64()))
                            .unwrap_or(200);
                        let resp_str = resp.to_string().to_lowercase();
                        if attempt == 0 && (code == NONCE_ERROR_CODE || resp_str.contains("invalid nonce")) {
                            warn!("[{}] invalid nonce (21104) — refreshing and retrying once", self.venue);
                            let _ = self.refresh_nonce().await;
                            continue;
                        }
                        if code == 200 {
                            self.nonce.store(nonce + 1, Ordering::SeqCst);
                        }
                        last_resp = Some(resp);
                        break;
                    }
                    Err(e) => {
                        send_err = Some(e.to_string());
                        break;
                    }
                }
            }
        }
        let ack_ts = now_us();

        if let Some(err) = send_err {
            self.pending_orders.lock().remove(&coi);
            return TakerOutcome {
                status: OrderStatus::Rejected,
                order_id: Some(coi.to_string()),
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: err.contains("RATE_LIMITED"),
                margin_rejected: false,
                unresolved: false,
                err: Some(err),
                send_ts_us: send_ts,
                ack_ts_us: ack_ts,
                fill_ts_us: ack_ts,
            };
        }

        if let Some(resp) = last_resp {
            let code = resp
                .get("code")
                .and_then(|c| c.as_i64())
                .or_else(|| resp.get("error").and_then(|e| e.get("code")).and_then(|c| c.as_i64()))
                .unwrap_or(200);
            if code != 200 {
                self.pending_orders.lock().remove(&coi);
                let msg = resp.to_string();
                let low = msg.to_lowercase();
                return TakerOutcome {
                    status: OrderStatus::Rejected,
                    order_id: Some(coi.to_string()),
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: low.contains("rate limit") || code == 429,
                    margin_rejected: low.contains("margin") || low.contains("collateral"),
                    unresolved: false,
                    err: Some(msg),
                    send_ts_us: send_ts,
                    ack_ts_us: ack_ts,
                    fill_ts_us: ack_ts,
                };
            }
        }

        match tokio::time::timeout(Duration::from_secs(6), rx).await {
            Ok(Ok(info)) => {
                let low = info.status.to_lowercase();
                let margin_rej = low.contains("margin") || low.contains("position-not-allowed");
                let status = if info.filled_base > 1e-12 {
                    OrderStatus::Filled
                } else if margin_rej {
                    OrderStatus::Rejected
                } else {
                    OrderStatus::Canceled
                };
                TakerOutcome {
                    status,
                    order_id: Some(coi.to_string()),
                    filled_qty: info.filled_base,
                    avg_px: info.avg_px,
                    rate_limited: false,
                    margin_rejected: margin_rej,
                    unresolved: false,
                    err: if info.filled_base <= 1e-12 {
                        Some(info.status)
                    } else {
                        None
                    },
                    send_ts_us: send_ts,
                    ack_ts_us: ack_ts,
                    fill_ts_us: info.recv_ts_us,
                }
            }
            _ => {
                self.pending_orders.lock().remove(&coi);
                warn!("[{}] settle timeout for coi={}", self.venue, coi);
                TakerOutcome {
                    status: OrderStatus::Unknown,
                    order_id: Some(coi.to_string()),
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
        }
    }

    async fn sync_nonce_before_hedge(&self) {
        if self.signer.is_none() {
            return;
        }
        // Zero-latency hot path: skip the 140ms blocking REST `/api/v1/nextNonce` when local nonce
        // was already initialized & refreshed within the last 60s (kept warm every 35s during
        // background reconcile + pre-warmed before Maker placement; `send_taker_ioc` retains
        // automatic 1-shot 21104 invalid-nonce refresh+retry if a co-located process bumped it!).
        const NONCE_WARM_TTL_US: i64 = 60_000_000;
        if self.nonce_init.load(Ordering::Acquire) {
            let age_us = now_us() - self.nonce_synced_us.load(Ordering::Acquire);
            if (0..=NONCE_WARM_TTL_US).contains(&age_us) {
                return;
            }
        }
        if let Err(e) = self.refresh_nonce().await {
            debug!("[{}] pre-hedge nonce sync warning: {}", self.venue, e);
        }
    }

    async fn fetch_account_snapshot(&self) -> Result<AccountSnapshot> {
        let signer = self.signer.as_ref().ok_or_else(|| anyhow!("no signer"))?;
        // Opportunistically pre-warm Lighter nonce off the hot path every 35s when idle
        // (never blocks or contends with an active order submission via `try_lock`).
        if now_us() - self.nonce_synced_us.load(Ordering::Acquire) >= 35_000_000 {
            if let Ok(_idle_guard) = self.submit_lock.try_lock() {
                let _ = self.refresh_nonce().await;
            }
        }
        let body: Value = self
            .http
            .get(format!("{}/api/v1/account", self.rest_url))
            .query(&[
                ("by", "index"),
                ("value", &signer.account_index.to_string()),
            ])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let acct = body
            .get("accounts")
            .and_then(|a| a.as_array())
            .and_then(|a| a.first())
            .ok_or_else(|| anyhow!("[{}] account not found", self.venue))?;
        let total = parse_val_f64(acct.get("total_asset_value"));
        let coll = parse_val_f64(acct.get("collateral"));
        let avail = parse_val_f64(acct.get("available_balance"));
        let id_map = self.id_to_sym.read().clone();

        let mut positions = Vec::new();
        if let Some(arr) = acct.get("positions").and_then(|p| p.as_array()) {
            for p in arr {
                let qty = parse_val_f64(p.get("position"));
                if qty.abs() <= 1e-12 {
                    continue;
                }
                let sign = parse_val_f64(p.get("sign"));
                let signed = qty * if sign < 0.0 { -1.0 } else { 1.0 };
                let mid = p.get("market_id").and_then(|v| v.as_i64()).unwrap_or(-1);
                let sym = id_map
                    .get(&mid)
                    .cloned()
                    .or_else(|| p.get("symbol").and_then(|s| s.as_str()).map(|s| s.to_uppercase()))
                    .unwrap_or_else(|| format!("MKT_{mid}"));
                positions.push(VenuePosition {
                    symbol: sym,
                    size: signed,
                    entry_px: p.get("avg_entry_price").map(|v| parse_val_f64(Some(v))).filter(|x| *x > 0.0),
                    unrealized_pnl: p.get("unrealized_pnl").map(|v| parse_val_f64(Some(v))),
                    liq_px: p.get("liquidation_price").map(|v| parse_val_f64(Some(v))).filter(|x| *x > 0.0),
                });
            }
        }
        Ok(AccountSnapshot {
            venue: Some(self.venue),
            equity_usd: total,
            free_collateral_usd: avail,
            margin_used_usd: (coll - avail).max(0.0),
            positions,
            ts_us: now_us(),
        })
    }
}

fn parse_val_f64(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Parse Lighter `/api/v1/accountLimits` account-tier fee ticks into basis points.
/// Lighter encodes fee ticks in 1e-6 units (`0.01 bp` per tick): e.g. 40 -> 0.40 bp, 280 -> 2.80 bp.
fn parse_account_fee_bps(body: &Value) -> Option<(f64, f64, String)> {
    let m_tick = body.get("current_maker_fee_tick")?;
    let t_tick = body.get("current_taker_fee_tick")?;
    let maker_bps = (parse_val_f64(Some(m_tick)) / 100.0).max(0.0);
    let taker_bps = (parse_val_f64(Some(t_tick)) / 100.0).max(0.0);
    if !maker_bps.is_finite() || !taker_bps.is_finite() {
        return None;
    }
    let tier = body
        .get("user_tier_name")
        .or_else(|| body.get("user_tier"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    Some((maker_bps, taker_bps, tier))
}

/// Parses Lighter `/api/v1/orderBookDetails` into `market_id -> initial_margin_fraction` (1e-4 units,
/// e.g. `5000` = 50% IMR / 2x on Lighter-RH, `3333` = 33.3% / 3x for CASHCAT on Lighter-Main).
pub(crate) fn parse_lighter_imf_map(body: &Value) -> HashMap<i64, f64> {
    let mut out = HashMap::new();
    let Some(arr) = body.get("order_book_details").and_then(|v| v.as_array()) else {
        return out;
    };
    for row in arr {
        let Some(mid) = row.get("market_id").and_then(|v| v.as_i64()) else {
            continue;
        };
        let parse_num = |key: &str| -> Option<f64> {
            row.get(key).and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_i64().map(|n| n as f64))
                    .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
            })
        };
        let imf = parse_num("default_initial_margin_fraction")
            .filter(|&x| x > 0.0 && x.is_finite())
            .or_else(|| {
                parse_num("min_initial_margin_fraction").filter(|&x| x > 0.0 && x.is_finite())
            });
        if let Some(v) = imf {
            out.insert(mid, v);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lighter_rate_limiter_reserve() {
        let rl = LighterRateLimiter::new(10, 4);
        assert_eq!(rl.remaining(), 10);
        // Non-hedge requests capped at 10 - 4 = 6
        for _ in 0..6 {
            assert!(rl.try_acquire(false));
        }
        assert!(!rl.try_acquire(false));
        assert!(!rl.can_open_upstream());
        // Hedge priority can still use the 4 reserved slots!
        for _ in 0..4 {
            assert!(rl.try_acquire(true));
        }
        assert!(!rl.try_acquire(true));
        assert_eq!(rl.remaining(), 0);
    }

    #[test]
    fn test_lighter_funding_rate_parsing_8h_to_1h() {
        let books = Arc::new(RwLock::new(HashMap::new()));
        let specs = Arc::new(RwLock::new(HashMap::new()));
        let adp = LighterRhAdapter::new(None, books, specs, 34, 12);
        adp.id_to_sym.write().insert(2, "HYPE".into());
        adp.id_to_sym.write().insert(15, "NVDA".into());

        let (tx, mut rx) = mpsc::unbounded_channel();
        let body: Value = serde_json::from_str(
            r#"{
                "code": 200,
                "funding_rates": [
                    {"market_id": 2, "exchange": "binance", "symbol": "HYPE", "rate": -0.00005},
                    {"market_id": 2, "exchange": "lighter", "symbol": "HYPE", "rate": -0.000072},
                    {"market_id": 15, "exchange": "lighter", "symbol": "NVDA", "rate": 0.00008},
                    {"market_id": 99, "exchange": "lighter", "symbol": "UNKNOWN", "rate": 0.0001}
                ]
            }"#,
        )
        .unwrap();
        let n = adp.parse_funding_rates_payload(&body, 1_000_000, &tx);
        assert_eq!(n, 2);

        match rx.try_recv().unwrap() {
            MarketEvent::Funding(f) => {
                assert_eq!(f.venue, VenueId::LighterRh);
                assert_eq!(f.symbol, "HYPE");
                assert!((f.hourly_rate - (-0.000009)).abs() < 1e-12);
            }
            _ => panic!("expected Funding"),
        }
        match rx.try_recv().unwrap() {
            MarketEvent::Funding(f) => {
                assert_eq!(f.symbol, "NVDA");
                assert!((f.hourly_rate - 0.00001).abs() < 1e-12);
            }
            _ => panic!("expected Funding"),
        }
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn test_lighter_account_limits_fee_tick_parsing() {
        let adv = json!({
            "code": 200,
            "user_tier_name": "advanced",
            "current_maker_fee_tick": 40,
            "current_taker_fee_tick": 280
        });
        let (m, t, tier) = parse_account_fee_bps(&adv).unwrap();
        assert_eq!(tier, "advanced");
        assert!((m - 0.40).abs() < 1e-9);
        assert!((t - 2.80).abs() < 1e-9);

        let std_tier = json!({
            "code": 200,
            "user_tier_name": "standard",
            "current_maker_fee_tick": 0,
            "current_taker_fee_tick": 0
        });
        let (m0, t0, tier0) = parse_account_fee_bps(&std_tier).unwrap();
        assert_eq!(tier0, "standard");
        assert_eq!(m0, 0.0);
        assert_eq!(t0, 0.0);
    }

    #[test]
    fn test_lighter_imf_map_parsing() {
        let body = json!({
            "order_book_details": [
                {"market_id": 36, "symbol": "CASHCAT", "default_initial_margin_fraction": 5000, "min_initial_margin_fraction": 3333},
                {"market_id": 221, "symbol": "CASHCAT", "default_initial_margin_fraction": 3333, "min_initial_margin_fraction": 3333},
                {"market_id": 27, "symbol": "AAVE", "default_initial_margin_fraction": "1000", "min_initial_margin_fraction": 1000}
            ]
        });
        let map = parse_lighter_imf_map(&body);
        assert_eq!(map.get(&36).copied(), Some(5000.0));
        assert_eq!(map.get(&221).copied(), Some(3333.0));
        assert_eq!(map.get(&27).copied(), Some(1000.0));
    }
}
