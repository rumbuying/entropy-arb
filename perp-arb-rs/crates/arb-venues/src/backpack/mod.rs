//! Backpack Exchange Perpetual Futures adapter (`https://api.backpack.exchange`, `wss://ws.backpack.exchange`).
//!
//! Features:
//! - Pure-Rust Ed25519 signing (`BackpackSigner`) with zero extra crate dependencies.
//! - Public market discovery (`GET /api/v1/markets`, `/api/v1/markPrices`, `/api/v1/tickers`)
//!   and 72h 1-hour historical funding rates (`GET /api/v1/fundingRates`).
//! - Live L2 orderbook (`depth.<sym>` incremental deltas + REST `/api/v1/depth` bootstrap/resync +
//!   `bookTicker.<sym>` liveness/drift guard) & live funding (`markPrice.<sym>`).
//! - Authenticated private WS (`account.orderUpdate`) for instant Maker/Taker fill & order status updates.
//! - Maker PostOnly ALO (`postOnly: true, timeInForce: "GTC"`), Modify (cancel+replace),
//!   Cancel, Taker IOC (`timeInForce: "IOC"`), and `owned_orders`-safe `cancel_all` / `audit_orphan_orders`.

pub mod signer;

use crate::traits::*;
use anyhow::{anyhow, Result};
use arb_core::{
    now_us, AccountSnapshot, FillEvent, FundingUpdate, InstrumentSpec, OrderBook, OrderStatus,
    OrderUpdateEvent, Side, VenueId, VenuePosition,
};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use reqwest::Client;
use serde_json::{json, Value};
use signer::{BackpackSigner, DEFAULT_WINDOW_MS};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

pub const BACKPACK_REST_URL: &str = "https://api.backpack.exchange";
pub const BACKPACK_WS_URL: &str = "wss://ws.backpack.exchange";

/// Normalize Backpack native perp symbol to canonical Carry symbol.
///
/// Examples:
/// - `SOL_USDC_PERP` -> `SOL`
/// - `kPEPE_USDC_PERP` -> `KPEPE`
/// - `kBONK_USDC_PERP` -> `KBONK`
/// - `kSHIB_USDC_PERP` -> `KSHIB`
/// - `NVDA.US_USDC_PERP` -> `NVDA`
/// - `SPCX.US_USDC_PERP` -> `SPCX`
pub fn backpack_canonical_symbol(raw: &str) -> String {
    let mut s = raw.trim().to_uppercase();
    for suf in ["_USDC_PERP", "_USDT_PERP", "_USD_PERP", "-PERP", "_PERP"] {
        if let Some(stripped) = s.strip_suffix(suf) {
            s = stripped.to_string();
            break;
        }
    }
    if let Some(stripped) = s.strip_suffix(".US") {
        s = stripped.to_string();
    }
    match s.as_str() {
        "1000PEPE" => "KPEPE".into(),
        "1000BONK" => "KBONK".into(),
        "1000SHIB" => "KSHIB".into(),
        "1000FLOKI" => "KFLOKI".into(),
        _ => s,
    }
}

/// True if Backpack native symbol is a US-equity / RWA tokenized stock perp (`*.US_USDC_PERP`).
pub fn backpack_is_us_equity(native_symbol: &str) -> bool {
    let up = native_symbol.trim().to_uppercase();
    up.contains(".US_")
}

#[derive(Debug, Clone)]
pub struct BackpackMarketSummary {
    pub native_symbol: String,
    pub canonical_symbol: String,
    pub is_us_equity: bool,
    pub mark_price: f64,
    pub funding_rate_1h: f64,
    pub quote_volume_24h: f64,
}

/// Public bulk snapshot for Carry auto-discovery & live funding (2-3 fast REST calls).
pub async fn fetch_backpack_market_summaries(http: &Client) -> Result<Vec<BackpackMarketSummary>> {
    let f_mkts = async {
        http.get(format!("{BACKPACK_REST_URL}/api/v1/markets"))
            .send()
            .await?
            .json::<Value>()
            .await
    };
    let f_marks = async {
        http.get(format!("{BACKPACK_REST_URL}/api/v1/markPrices"))
            .send()
            .await?
            .json::<Value>()
            .await
    };
    let f_ticks = async {
        http.get(format!("{BACKPACK_REST_URL}/api/v1/tickers"))
            .send()
            .await?
            .json::<Value>()
            .await
    };
    let (r_mkts, r_marks, r_ticks) = tokio::join!(f_mkts, f_marks, f_ticks);
    let mkts = r_mkts.map_err(|e| anyhow!("backpack /api/v1/markets: {e}"))?;
    let marks = r_marks.map_err(|e| anyhow!("backpack /api/v1/markPrices: {e}"))?;
    let ticks = r_ticks.ok();

    let mut open_perps: HashSet<String> = HashSet::new();
    if let Some(arr) = mkts.as_array() {
        for m in arr {
            let mtype = m.get("marketType").and_then(|v| v.as_str()).unwrap_or("");
            let state = m.get("orderBookState").and_then(|v| v.as_str()).unwrap_or("");
            if mtype == "PERP" && state.eq_ignore_ascii_case("Open") {
                if let Some(sym) = m.get("symbol").and_then(|v| v.as_str()) {
                    open_perps.insert(sym.to_string());
                }
            }
        }
    }

    let mut vol_map: HashMap<String, f64> = HashMap::new();
    if let Some(arr) = ticks.as_ref().and_then(|v| v.as_array()) {
        for t in arr {
            if let Some(sym) = t.get("symbol").and_then(|v| v.as_str()) {
                let qv = j_f64(t.get("quoteVolume"));
                if qv.is_finite() && qv >= 0.0 {
                    vol_map.insert(sym.to_string(), qv);
                }
            }
        }
    }

    let mut out = Vec::new();
    if let Some(arr) = marks.as_array() {
        for mp in arr {
            let Some(native) = mp.get("symbol").and_then(|v| v.as_str()) else {
                continue;
            };
            if !open_perps.is_empty() && !open_perps.contains(native) {
                continue;
            }
            if !native.to_uppercase().ends_with("_PERP") {
                continue;
            }
            let mark_price = j_f64(mp.get("markPrice").or_else(|| mp.get("indexPrice")));
            let funding_rate_1h = j_f64(mp.get("fundingRate"));
            if !(mark_price.is_finite() && mark_price > 0.0 && funding_rate_1h.is_finite()) {
                continue;
            }
            let quote_volume_24h = vol_map.get(native).copied().unwrap_or(0.0);
            out.push(BackpackMarketSummary {
                native_symbol: native.to_string(),
                canonical_symbol: backpack_canonical_symbol(native),
                is_us_equity: backpack_is_us_equity(native),
                mark_price,
                funding_rate_1h,
                quote_volume_24h,
            });
        }
    }
    Ok(out)
}

/// Fast 2-call live funding fetch for Carry rebalance cycles (`/api/v1/markPrices` + `/api/v1/tickers`).
pub async fn fetch_backpack_live_funding(http: &Client) -> Result<Vec<BackpackMarketSummary>> {
    let f_marks = async {
        http.get(format!("{BACKPACK_REST_URL}/api/v1/markPrices"))
            .send()
            .await?
            .json::<Value>()
            .await
    };
    let f_ticks = async {
        http.get(format!("{BACKPACK_REST_URL}/api/v1/tickers"))
            .send()
            .await?
            .json::<Value>()
            .await
    };
    let (r_marks, r_ticks) = tokio::join!(f_marks, f_ticks);
    let marks = r_marks.map_err(|e| anyhow!("backpack /api/v1/markPrices: {e}"))?;
    let ticks = r_ticks.ok();

    let mut vol_map: HashMap<String, f64> = HashMap::new();
    if let Some(arr) = ticks.as_ref().and_then(|v| v.as_array()) {
        for t in arr {
            if let Some(sym) = t.get("symbol").and_then(|v| v.as_str()) {
                let qv = j_f64(t.get("quoteVolume"));
                if qv.is_finite() && qv >= 0.0 {
                    vol_map.insert(sym.to_string(), qv);
                }
            }
        }
    }

    let mut out = Vec::new();
    if let Some(arr) = marks.as_array() {
        for mp in arr {
            let Some(native) = mp.get("symbol").and_then(|v| v.as_str()) else {
                continue;
            };
            if !native.to_uppercase().ends_with("_PERP") {
                continue;
            }
            let mark_price = j_f64(mp.get("markPrice").or_else(|| mp.get("indexPrice")));
            let funding_rate_1h = j_f64(mp.get("fundingRate"));
            if !(mark_price.is_finite() && mark_price > 0.0 && funding_rate_1h.is_finite()) {
                continue;
            }
            out.push(BackpackMarketSummary {
                native_symbol: native.to_string(),
                canonical_symbol: backpack_canonical_symbol(native),
                is_us_equity: backpack_is_us_equity(native),
                mark_price,
                funding_rate_1h,
                quote_volume_24h: vol_map.get(native).copied().unwrap_or(0.0),
            });
        }
    }
    Ok(out)
}

/// Fetch Backpack 1-hour settled funding rate history (`GET /api/v1/fundingRates`).
/// Returns hourly rates newest-first (up to `limit`, e.g. 72).
pub async fn fetch_backpack_funding_history(
    http: &Client,
    native_symbol: &str,
    limit: usize,
) -> Result<Vec<f64>> {
    let url = format!(
        "{BACKPACK_REST_URL}/api/v1/fundingRates?symbol={}&limit={}",
        native_symbol,
        limit.clamp(1, 200)
    );
    let resp = http.get(&url).send().await?.json::<Value>().await?;
    let arr = resp
        .as_array()
        .ok_or_else(|| anyhow!("backpack fundingRates not array"))?;
    let mut rates = Vec::with_capacity(arr.len());
    for row in arr {
        if let Some(r) = row
            .get("fundingRate")
            .and_then(|v| v.as_str().and_then(|s| s.parse::<f64>().ok()).or_else(|| v.as_f64()))
        {
            if r.is_finite() {
                rates.push(r);
            }
        }
    }
    Ok(rates)
}

pub struct BackpackAdapter {
    signer: Option<Arc<BackpackSigner>>,
    http: Client,
    books: SharedBooks,
    specs: SharedSpecs,
    market_tx: mpsc::UnboundedSender<MarketEvent>,
    private_tx: mpsc::UnboundedSender<PrivateEvent>,
    deduper: Arc<Mutex<FillDeduper>>,
    /// Maps Backpack `order_id -> (canonical_symbol, client_order_id_str, client_id_u32)`
    /// for orders submitted by THIS engine instance (ensures safe cancel_all / audit_orphan_orders).
    owned_orders: Arc<Mutex<HashMap<String, (String, String, u32)>>>,
    /// Maps numeric `clientId: u32 -> engine client_order_id: String`.
    cid_map: Arc<Mutex<HashMap<u32, String>>>,
    cid_seq: AtomicU32,
}

impl BackpackAdapter {
    pub fn new(
        signer: Option<Arc<BackpackSigner>>,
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
        let seed_cid = ((now_us().max(1) as u64) % 900_000_000) as u32 + 1000;
        Ok(Self {
            signer,
            http,
            books,
            specs,
            market_tx,
            private_tx,
            deduper: Arc::new(Mutex::new(FillDeduper::new(4096))),
            owned_orders: Arc::new(Mutex::new(HashMap::new())),
            cid_map: Arc::new(Mutex::new(HashMap::new())),
            cid_seq: AtomicU32::new(seed_cid),
        })
    }

    pub fn has_signer(&self) -> bool {
        self.signer.is_some()
    }

    fn alloc_client_id(&self, cloid: &str) -> u32 {
        let cid = self.cid_seq.fetch_add(1, Ordering::Relaxed).max(1);
        let mut map = self.cid_map.lock();
        if map.len() > 4096 {
            map.clear();
        }
        map.insert(cid, cloid.to_string());
        cid
    }

    fn native_sym(&self, canonical: &str) -> String {
        let cu = canonical.to_uppercase();
        if let Some(sp) = self.specs.read().get(&(VenueId::Backpack, cu.clone())) {
            return sp.venue_symbol.clone();
        }
        format!("{cu}_USDC_PERP")
    }

    async fn fetch_account_fees(&self) -> (f64, f64, f64) {
        let Some(signer) = self.signer.as_ref() else {
            return (2.0, 5.0, 5.0);
        };
        let hdrs = signer.rest_headers("accountQuery", &[], DEFAULT_WINDOW_MS);
        let mut req = self.http.get(format!("{BACKPACK_REST_URL}/api/v1/account"));
        for (k, v) in hdrs {
            req = req.header(&k, &v);
        }
        let Ok(resp) = req.send().await else {
            return (2.0, 5.0, 5.0);
        };
        if !resp.status().is_success() {
            return (2.0, 5.0, 5.0);
        }
        let Ok(val) = resp.json::<Value>().await else {
            return (2.0, 5.0, 5.0);
        };
        // Backpack returns `futuresMakerFee` / `futuresTakerFee` directly in basis points (e.g. "2", "5").
        let maker_bp = j_f64(val.get("futuresMakerFee"));
        let taker_bp = j_f64(val.get("futuresTakerFee"));
        let lev = j_f64(val.get("leverageLimit"));
        let m = if maker_bp.is_finite() && maker_bp >= 0.0 && maker_bp <= 50.0 {
            maker_bp
        } else {
            2.0
        };
        let t = if taker_bp.is_finite() && taker_bp >= 0.0 && taker_bp <= 50.0 {
            taker_bp
        } else {
            5.0
        };
        let l = if lev.is_finite() && lev >= 1.0 && lev <= 100.0 {
            lev
        } else {
            5.0
        };
        (m, t, l)
    }

    /// Load Backpack PERP market specs for requested `(canonical, optional_override)` symbols
    /// and seed initial REST depth snapshots.
    pub async fn load_markets(&self, symbols: &[(String, Option<String>)]) -> Result<()> {
        let (mkts_res, (acct_maker_bp, acct_taker_bp, acct_lev)) = tokio::join!(
            async {
                self.http
                    .get(format!("{BACKPACK_REST_URL}/api/v1/markets"))
                    .send()
                    .await?
                    .json::<Value>()
                    .await
            },
            self.fetch_account_fees()
        );
        let mkts = mkts_res.map_err(|e| anyhow!("backpack load_markets: {e}"))?;
        let arr = mkts
            .as_array()
            .ok_or_else(|| anyhow!("backpack /api/v1/markets not an array"))?;

        // Build lookup by native uppercase AND by canonical symbol
        let mut by_native: HashMap<String, &Value> = HashMap::new();
        let mut by_canon: HashMap<String, &Value> = HashMap::new();
        for m in arr {
            if m.get("marketType").and_then(|v| v.as_str()) != Some("PERP") {
                continue;
            }
            if !m
                .get("orderBookState")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .eq_ignore_ascii_case("Open")
            {
                continue;
            }
            let Some(native) = m.get("symbol").and_then(|v| v.as_str()) else {
                continue;
            };
            by_native.insert(native.to_uppercase(), m);
            by_canon.insert(backpack_canonical_symbol(native), m);
        }

        let mut loaded = 0usize;
        let mut seed_pairs: Vec<(String, String)> = Vec::new();
        for (canon, ov) in symbols {
            let cu = canon.to_uppercase();
            let row = ov
                .as_deref()
                .and_then(|n| by_native.get(&n.to_uppercase()).copied())
                .or_else(|| by_canon.get(&cu).copied());
            let Some(row) = row else {
                debug!("[backpack] market not listed for {cu}");
                continue;
            };
            let native = row
                .get("symbol")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let tick = j_f64(
                row.get("filters")
                    .and_then(|f| f.get("price"))
                    .and_then(|p| p.get("tickSize")),
            );
            let step = j_f64(
                row.get("filters")
                    .and_then(|f| f.get("quantity"))
                    .and_then(|q| q.get("stepSize")),
            );
            let min_qty = j_f64(
                row.get("filters")
                    .and_then(|f| f.get("quantity"))
                    .and_then(|q| q.get("minQuantity")),
            );
            let tick = if tick > 0.0 { tick } else { 0.01 };
            let step = if step > 0.0 { step } else { 0.001 };
            let min_base = if min_qty > 0.0 { min_qty } else { step };
            // Derive per-market max leverage from imfFunction.base if available, capped by account leverageLimit
            let imf_base = j_f64(row.get("imfFunction").and_then(|f| f.get("base")));
            let mkt_lev = if imf_base > 0.0 && imf_base <= 1.0 {
                (1.0 / imf_base).min(acct_lev)
            } else {
                acct_lev
            };

            let spec = InstrumentSpec {
                venue: VenueId::Backpack,
                symbol: cu.clone(),
                venue_symbol: native.clone(),
                market_id: loaded as i64,
                tick_size: tick,
                step_size: step,
                min_notional: 5.0,
                min_base,
                max_leverage: mkt_lev.max(1.0),
                maker_fee_bps: acct_maker_bp,
                taker_fee_bps: acct_taker_bp,
                price_decimals: decimals_from_step(tick),
                size_decimals: decimals_from_step(step),
                use_hl_sigfig: false,
                tick_tiers: Vec::new(),
            };
            self.specs.write().insert((VenueId::Backpack, cu.clone()), spec);
            self.books
                .write()
                .entry((VenueId::Backpack, cu.clone()))
                .or_insert_with(OrderBook::new);
            seed_pairs.push((cu, native));
            loaded += 1;
        }

        // Seed initial REST depth snapshots concurrently (chunked by 8 to be polite on rate limits)
        seed_rest_depths(&self.http, &self.books, &seed_pairs).await;

        info!(
            "[backpack] loaded {} market specs (maker={:.1}bp taker={:.1}bp lev={:.0}x)",
            loaded, acct_maker_bp, acct_taker_bp, acct_lev
        );
        Ok(())
    }

    /// Spawn public (`depth`, `bookTicker`, `markPrice`) + authenticated private (`account.orderUpdate`) WS stream.
    pub fn spawn_streams(&self, symbols: Vec<String>, mut shutdown: watch::Receiver<bool>) {
        let books = Arc::clone(&self.books);
        let specs = Arc::clone(&self.specs);
        let http = self.http.clone();
        let signer = self.signer.clone();
        let market_tx = self.market_tx.clone();
        let private_tx = self.private_tx.clone();
        let deduper = Arc::clone(&self.deduper);
        let owned_orders = Arc::clone(&self.owned_orders);
        let cid_map = Arc::clone(&self.cid_map);

        tokio::spawn(async move {
            let mut backoff_ms = 1000u64;
            loop {
                if *shutdown.borrow() {
                    break;
                }
                // Resolve current native <-> canonical pairs from loaded specs
                let mut native_to_canon: HashMap<String, String> = HashMap::new();
                let mut seed_pairs: Vec<(String, String)> = Vec::new();
                {
                    let sp_r = specs.read();
                    for sym in &symbols {
                        let cu = sym.to_uppercase();
                        if let Some(sp) = sp_r.get(&(VenueId::Backpack, cu.clone())) {
                            native_to_canon.insert(sp.venue_symbol.clone(), cu.clone());
                            seed_pairs.push((cu, sp.venue_symbol.clone()));
                        }
                    }
                }
                if seed_pairs.is_empty() {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }

                match connect_async(BACKPACK_WS_URL).await {
                    Ok((ws, _)) => {
                        backoff_ms = 1000;
                        info!(
                            "[backpack] WS connected ({} symbols, private={})",
                            seed_pairs.len(),
                            signer.is_some()
                        );
                        let (mut write, mut read) = ws.split();

                        // Subscribe public streams in batches of 30 channels
                        let mut pub_params: Vec<String> = Vec::with_capacity(seed_pairs.len() * 3);
                        for (_, native) in &seed_pairs {
                            pub_params.push(format!("depth.200ms.{native}"));
                            pub_params.push(format!("bookTicker.{native}"));
                            pub_params.push(format!("markPrice.{native}"));
                        }
                        let mut sub_ok = true;
                        for chunk in pub_params.chunks(30) {
                            let msg = json!({
                                "method": "SUBSCRIBE",
                                "params": chunk,
                            });
                            if write.send(Message::Text(msg.to_string())).await.is_err() {
                                sub_ok = false;
                                break;
                            }
                        }
                        // Subscribe authenticated private orderUpdate stream
                        if sub_ok {
                            if let Some(ref sg) = signer {
                                let sig_arr = sg.ws_subscribe_signature(DEFAULT_WINDOW_MS);
                                let priv_msg = json!({
                                    "method": "SUBSCRIBE",
                                    "params": ["account.orderUpdate"],
                                    "signature": sig_arr,
                                });
                                if write.send(Message::Text(priv_msg.to_string())).await.is_err() {
                                    sub_ok = false;
                                } else {
                                    let _ = private_tx.send(PrivateEvent::StreamReady(VenueId::Backpack));
                                }
                            }
                        }
                        if !sub_ok {
                            warn!("[backpack] WS subscribe failed, reconnecting");
                            let _ = market_tx.send(MarketEvent::StreamDown(VenueId::Backpack));
                            continue;
                        }
                        let _ = market_tx.send(MarketEvent::StreamUp(VenueId::Backpack));

                        // Refresh REST depth snapshots right after subscribing so incremental deltas apply cleanly
                        {
                            let h_bg = http.clone();
                            let b_bg = Arc::clone(&books);
                            let pairs_bg = seed_pairs.clone();
                            tokio::spawn(async move {
                                seed_rest_depths(&h_bg, &b_bg, &pairs_bg).await;
                            });
                        }

                        let mut last_resync: HashMap<String, Instant> = HashMap::new();
                        let mut ping_iv = tokio::time::interval(Duration::from_secs(25));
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
                                    if write.send(Message::Ping(Vec::new())).await.is_err() {
                                        break;
                                    }
                                }
                                next_msg = read.next() => {
                                    match next_msg {
                                        Some(Ok(Message::Text(txt))) => {
                                            if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                                                let need_resync = handle_backpack_ws_msg(
                                                    &val,
                                                    &native_to_canon,
                                                    &books,
                                                    &market_tx,
                                                    &private_tx,
                                                    &deduper,
                                                    &owned_orders,
                                                    &cid_map,
                                                );
                                                if let Some((canon, native)) = need_resync {
                                                    let allow = last_resync
                                                        .get(&canon)
                                                        .map(|t| t.elapsed() >= Duration::from_secs(3))
                                                        .unwrap_or(true);
                                                    if allow {
                                                        last_resync.insert(canon.clone(), Instant::now());
                                                        let h_bg = http.clone();
                                                        let b_bg = Arc::clone(&books);
                                                        tokio::spawn(async move {
                                                            let _ = fetch_and_apply_depth(&h_bg, &b_bg, &canon, &native).await;
                                                        });
                                                    }
                                                }
                                            }
                                        }
                                        Some(Ok(Message::Ping(p))) => {
                                            let _ = write.send(Message::Pong(p)).await;
                                        }
                                        Some(Ok(Message::Pong(_))) => {}
                                        Some(Ok(Message::Close(_))) | None => {
                                            warn!("[backpack] WS closed, reconnecting...");
                                            break;
                                        }
                                        Some(Err(e)) => {
                                            warn!("[backpack] WS read error: {e}");
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        let _ = market_tx.send(MarketEvent::StreamDown(VenueId::Backpack));
                        if signer.is_some() {
                            let _ = private_tx.send(PrivateEvent::StreamDown(VenueId::Backpack));
                        }
                    }
                    Err(e) => {
                        warn!("[backpack] WS connect failed: {e}");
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

    async fn execute_order_rest(
        &self,
        native_symbol: &str,
        side: Side,
        px_str: &str,
        qty_str: &str,
        tif: &str,
        post_only: bool,
        reduce_only: bool,
        cid_u32: u32,
    ) -> Result<(u16, Value)> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("backpack signer not configured"))?;
        let side_str = match side {
            Side::Buy => "Bid",
            Side::Sell => "Ask",
        };
        let mut params: Vec<(String, String)> = vec![
            ("clientId".into(), cid_u32.to_string()),
            ("orderType".into(), "Limit".into()),
            ("price".into(), px_str.to_string()),
            ("quantity".into(), qty_str.to_string()),
            ("side".into(), side_str.into()),
            ("symbol".into(), native_symbol.to_string()),
            ("timeInForce".into(), tif.to_string()),
        ];
        let mut body = json!({
            "clientId": cid_u32,
            "orderType": "Limit",
            "price": px_str,
            "quantity": qty_str,
            "side": side_str,
            "symbol": native_symbol,
            "timeInForce": tif,
        });
        if post_only {
            params.push(("postOnly".into(), "true".into()));
            body["postOnly"] = Value::Bool(true);
        }
        if reduce_only {
            params.push(("reduceOnly".into(), "true".into()));
            body["reduceOnly"] = Value::Bool(true);
        }
        let hdrs = signer.rest_headers("orderExecute", &params, DEFAULT_WINDOW_MS);
        let mut req = self
            .http
            .post(format!("{BACKPACK_REST_URL}/api/v1/order"))
            .json(&body);
        for (k, v) in hdrs {
            req = req.header(&k, &v);
        }
        let resp = req.send().await?;
        let code = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        let val = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!({ "raw": text }));
        Ok((code, val))
    }
}

#[async_trait]
impl ExchangeAdapter for BackpackAdapter {
    fn venue_id(&self) -> VenueId {
        VenueId::Backpack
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
                err: Some("backpack signer not configured".into()),
                rtt_us: now_us() - t0,
            };
        }
        let canon = req.symbol.to_uppercase();
        let (native, px, qty, px_dec, sz_dec) = {
            let sp_r = self.specs.read();
            match sp_r.get(&(VenueId::Backpack, canon.clone())) {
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
        let px_s = fmt_dec(px, px_dec);
        let qty_s = fmt_dec(qty, sz_dec);
        let cid_u32 = self.alloc_client_id(&req.client_order_id);

        match self
            .execute_order_rest(&native, req.side, &px_s, &qty_s, "GTC", true, req.reduce_only, cid_u32)
            .await
        {
            Ok((429, _)) => SubmitOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                client_order_id: req.client_order_id,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: true,
                err: Some("backpack_429".into()),
                rtt_us: now_us() - t0,
            },
            Ok((200 | 201 | 202, val)) => {
                let out = parse_backpack_order_ack(&val, req.client_order_id.clone(), true, now_us() - t0);
                if matches!(out.status, OrderStatus::Open | OrderStatus::PartiallyFilled) {
                    if let Some(ref oid) = out.order_id {
                        self.owned_orders
                            .lock()
                            .insert(oid.clone(), (canon, req.client_order_id, cid_u32));
                    }
                }
                out
            }
            Ok((code, val)) => {
                let s_low = val.to_string().to_lowercase();
                let is_cross = s_low.contains("post only")
                    || s_low.contains("post_only")
                    || s_low.contains("would cross")
                    || s_low.contains("immediately match")
                    || s_low.contains("invalid_order");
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
                    err: Some(format!("backpack HTTP {code}: {val}")),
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
        symbol: &str,
        order_id: &str,
        _client_order_id: &str,
    ) -> Result<(), String> {
        let Some(signer) = self.signer.as_ref() else {
            return Err("backpack signer not configured".into());
        };
        let native = self.native_sym(symbol);
        let params = vec![
            ("orderId".into(), order_id.to_string()),
            ("symbol".into(), native.clone()),
        ];
        let body = json!({
            "orderId": order_id,
            "symbol": native,
        });
        let hdrs = signer.rest_headers("orderCancel", &params, DEFAULT_WINDOW_MS);
        let mut req = self
            .http
            .delete(format!("{BACKPACK_REST_URL}/api/v1/order"))
            .json(&body);
        for (k, v) in hdrs {
            req = req.header(&k, &v);
        }
        let resp = req.send().await.map_err(|e| e.to_string())?;
        let code = resp.status().as_u16();
        let text = resp.text().await.unwrap_or_default();
        self.owned_orders.lock().remove(order_id);
        if (200..300).contains(&code) || code == 404 {
            return Ok(());
        }
        let low = text.to_lowercase();
        if low.contains("not found") || low.contains("unknown order") || low.contains("already") {
            return Ok(());
        }
        Err(format!("backpack cancel HTTP {code}: {text}"))
    }

    /// Safe cancel_all: cancels ONLY orders placed by this `BackpackAdapter` instance.
    async fn cancel_all(&self, symbol: Option<&str>) -> Result<(), String> {
        let targets: Vec<(String, String, String)> = {
            let owned = self.owned_orders.lock();
            owned
                .iter()
                .filter(|(_, (sym, _, _))| {
                    symbol
                        .map(|s| s.eq_ignore_ascii_case(sym))
                        .unwrap_or(true)
                })
                .map(|(oid, (sym, cloid, _))| (sym.clone(), oid.clone(), cloid.clone()))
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
                err: Some("backpack signer not configured".into()),
                send_ts_us,
                ack_ts_us: now_us(),
                fill_ts_us: 0,
            };
        }
        let canon = req.symbol.to_uppercase();
        let (native, px, qty, px_dec, sz_dec) = {
            let sp_r = self.specs.read();
            match sp_r.get(&(VenueId::Backpack, canon.clone())) {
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
        let px_s = fmt_dec(px, px_dec);
        let qty_s = fmt_dec(qty, sz_dec);
        let cid_u32 = self.alloc_client_id(&req.client_order_id);

        match self
            .execute_order_rest(&native, req.side, &px_s, &qty_s, "IOC", false, req.reduce_only, cid_u32)
            .await
        {
            Ok((429, _)) => TakerOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: true,
                margin_rejected: false,
                unresolved: false,
                err: Some("backpack_429".into()),
                send_ts_us,
                ack_ts_us: now_us(),
                fill_ts_us: 0,
            },
            Ok((200 | 201 | 202, val)) => {
                let ack_ts_us = now_us();
                let m = parse_backpack_order_ack(&val, req.client_order_id, false, ack_ts_us - send_ts_us);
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
                    margin_rejected: false,
                    unresolved: false,
                    err: m.err,
                    send_ts_us,
                    ack_ts_us,
                    fill_ts_us: if filled { ack_ts_us } else { 0 },
                }
            }
            Ok((code, val)) => {
                let low = val.to_string().to_lowercase();
                let margin_rej = low.contains("margin")
                    || low.contains("insufficient")
                    || low.contains("collateral");
                TakerOutcome {
                    status: OrderStatus::Rejected,
                    order_id: None,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: code == 429,
                    margin_rejected: margin_rej,
                    unresolved: code >= 500,
                    err: Some(format!("backpack HTTP {code}: {val}")),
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
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("backpack signer not configured"))?;

        let f_coll = async {
            let hdrs = signer.rest_headers("collateralQuery", &[], DEFAULT_WINDOW_MS);
            let mut req = self
                .http
                .get(format!("{BACKPACK_REST_URL}/api/v1/capital/collateral"));
            for (k, v) in hdrs {
                req = req.header(&k, &v);
            }
            let resp = req.send().await?;
            let code = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();
            if !(200..300).contains(&code) {
                return Err(anyhow!("backpack collateral HTTP {code}: {text}"));
            }
            serde_json::from_str::<Value>(&text).map_err(|e| anyhow!("backpack collateral JSON: {e}"))
        };
        let f_pos = async {
            let hdrs = signer.rest_headers("positionQuery", &[], DEFAULT_WINDOW_MS);
            let mut req = self.http.get(format!("{BACKPACK_REST_URL}/api/v1/position"));
            for (k, v) in hdrs {
                req = req.header(&k, &v);
            }
            let resp = req.send().await?;
            let code = resp.status().as_u16();
            if code == 404 {
                return Ok(Value::Array(Vec::new()));
            }
            let text = resp.text().await.unwrap_or_default();
            if !(200..300).contains(&code) {
                return Err(anyhow!("backpack position HTTP {code}: {text}"));
            }
            serde_json::from_str::<Value>(&text).map_err(|e| anyhow!("backpack position JSON: {e}"))
        };

        let (coll_res, pos_res) = tokio::join!(f_coll, f_pos);
        let coll = coll_res?;
        let pos_val = pos_res?;

        let equity = j_f64(coll.get("netEquity")).max(0.0);
        let raw_avail = j_f64(coll.get("netEquityAvailable")).max(0.0);
        let raw_used = (equity - raw_avail).max(0.0);

        let mut positions = Vec::new();
        let mut total_notional = 0.0f64;
        if let Some(arr) = pos_val.as_array() {
            for row in arr {
                let Some(raw_sym) = row.get("symbol").and_then(|v| v.as_str()) else {
                    continue;
                };
                let qty = j_f64(row.get("netQuantity"));
                if qty.abs() < 1e-12 {
                    continue;
                }
                let entry = j_f64(row.get("entryPrice"));
                let mark = j_f64(row.get("markPrice"));
                let upnl = j_f64(row.get("pnlUnrealized"));
                let liq = row
                    .get("estLiquidationPrice")
                    .map(|v| j_f64(Some(v)))
                    .filter(|&p| p > 0.0);
                let ref_px = if mark > 0.0 { mark } else { entry };
                total_notional += qty.abs() * ref_px;
                positions.push(VenuePosition {
                    symbol: backpack_canonical_symbol(raw_sym),
                    size: qty,
                    entry_px: if entry > 0.0 { Some(entry) } else { None },
                    unrealized_pnl: Some(upnl),
                    liq_px: liq,
                });
            }
        }
        // Enforce a 20% effective margin floor (5x cap, matching RiskManager across all venues)
        let eff_used = raw_used.max(total_notional * 0.20);
        let free = (equity - eff_used).max(0.0);
        Ok(AccountSnapshot {
            venue: Some(VenueId::Backpack),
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
                .map(|(oid, (sym, cloid, _))| (sym.clone(), oid.clone(), cloid.clone()))
                .collect()
        };
        let mut canceled = 0usize;
        for (sym, oid, cloid) in orphans {
            debug!("[backpack] cancelling arb orphan order {oid} on {sym}");
            if self.cancel_order(&sym, &oid, &cloid).await.is_ok() {
                canceled += 1;
            }
        }
        canceled
    }
}

async fn seed_rest_depths(http: &Client, books: &SharedBooks, pairs: &[(String, String)]) {
    for chunk in pairs.chunks(8) {
        let futs: Vec<_> = chunk
            .iter()
            .map(|(canon, native)| fetch_and_apply_depth(http, books, canon, native))
            .collect();
        let _ = futures_util::future::join_all(futs).await;
    }
}

async fn fetch_and_apply_depth(
    http: &Client,
    books: &SharedBooks,
    canon: &str,
    native: &str,
) -> Result<()> {
    let url = format!("{BACKPACK_REST_URL}/api/v1/depth?symbol={native}");
    let val = http.get(&url).send().await?.json::<Value>().await?;
    let bids = parse_levels(val.get("bids"));
    let asks = parse_levels(val.get("asks"));
    if bids.is_empty() || asks.is_empty() {
        return Ok(());
    }
    let seq = val
        .get("lastUpdateId")
        .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .unwrap_or(1);
    let mut b_w = books.write();
    b_w.entry((VenueId::Backpack, canon.to_string()))
        .or_insert_with(OrderBook::new)
        .apply_snapshot(bids, asks, seq);
    Ok(())
}

/// Process a single Backpack WS message.
/// Returns `Some((canon, native))` if a crossed/drifted book was detected and needs a REST depth resync.
#[allow(clippy::too_many_arguments)]
fn handle_backpack_ws_msg(
    val: &Value,
    native_to_canon: &HashMap<String, String>,
    books: &SharedBooks,
    market_tx: &mpsc::UnboundedSender<MarketEvent>,
    private_tx: &mpsc::UnboundedSender<PrivateEvent>,
    deduper: &Arc<Mutex<FillDeduper>>,
    owned_orders: &Arc<Mutex<HashMap<String, (String, String, u32)>>>,
    cid_map: &Arc<Mutex<HashMap<u32, String>>>,
) -> Option<(String, String)> {
    let stream = val.get("stream").and_then(|v| v.as_str()).unwrap_or("");
    let data = val.get("data").unwrap_or(val);

    if stream.starts_with("depth.") {
        let native = data.get("s").and_then(|v| v.as_str())?;
        let canon = native_to_canon
            .get(native)
            .cloned()
            .unwrap_or_else(|| backpack_canonical_symbol(native));
        let bid_deltas = parse_levels(data.get("b"));
        let ask_deltas = parse_levels(data.get("a"));
        let seq = data.get("u").and_then(|v| v.as_u64()).unwrap_or(0);
        let crossed = {
            let mut b_w = books.write();
            let ob = b_w
                .entry((VenueId::Backpack, canon.clone()))
                .or_insert_with(OrderBook::new);
            if ob.ready {
                ob.apply_delta(bid_deltas, ask_deltas, seq);
                ob.is_crossed()
            } else {
                false
            }
        };
        if crossed {
            return Some((canon, native.to_string()));
        }
        let _ = market_tx.send(MarketEvent::BookUpdated {
            venue: VenueId::Backpack,
            symbol: canon,
            recv_ts_us: now_us(),
        });
        return None;
    }

    if stream.starts_with("bookTicker.") {
        let native = data.get("s").and_then(|v| v.as_str())?;
        let canon = native_to_canon
            .get(native)
            .cloned()
            .unwrap_or_else(|| backpack_canonical_symbol(native));
        let bid_px = j_f64(data.get("b"));
        let bid_sz = j_f64(data.get("B"));
        let ask_px = j_f64(data.get("a"));
        let ask_sz = j_f64(data.get("A"));
        if bid_px <= 0.0 || ask_px <= 0.0 || bid_px >= ask_px {
            return None;
        }
        let mut need_resync = false;
        {
            let mut b_w = books.write();
            let ob = b_w
                .entry((VenueId::Backpack, canon.clone()))
                .or_insert_with(OrderBook::new);
            if !ob.ready {
                ob.apply_snapshot(vec![(bid_px, bid_sz)], vec![(ask_px, ask_sz)], 1);
            } else {
                ob.touch();
                if let (Some((bb, _)), Some((ba, _))) = (ob.best_bid(), ob.best_ask()) {
                    // If incremental depth drifted against live bookTicker BBO, schedule resync
                    if (bb - bid_px).abs() / bid_px > 0.0025
                        || (ba - ask_px).abs() / ask_px > 0.0025
                        || ob.is_crossed()
                    {
                        need_resync = true;
                    }
                }
            }
        }
        let _ = market_tx.send(MarketEvent::BookUpdated {
            venue: VenueId::Backpack,
            symbol: canon.clone(),
            recv_ts_us: now_us(),
        });
        if need_resync {
            return Some((canon, native.to_string()));
        }
        return None;
    }

    if stream.starts_with("markPrice.") {
        let native = data.get("s").and_then(|v| v.as_str())?;
        let canon = native_to_canon
            .get(native)
            .cloned()
            .unwrap_or_else(|| backpack_canonical_symbol(native));
        let mark_px = j_f64(data.get("p"));
        let rate_1h = j_f64(data.get("f"));
        if mark_px > 0.0 && rate_1h.is_finite() {
            let _ = market_tx.send(MarketEvent::Funding(FundingUpdate {
                venue: VenueId::Backpack,
                symbol: canon,
                hourly_rate: rate_1h,
                mark_px: Some(mark_px),
                recv_ts_us: now_us(),
            }));
        }
        return None;
    }

    if stream.starts_with("account.orderUpdate") {
        let ev_type = data.get("e").and_then(|v| v.as_str()).unwrap_or("");
        let native = data.get("s").and_then(|v| v.as_str()).unwrap_or("");
        let canon = native_to_canon
            .get(native)
            .cloned()
            .unwrap_or_else(|| backpack_canonical_symbol(native));
        let oid = data
            .get("i")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let cid_u32 = data.get("c").and_then(|v| v.as_u64()).map(|n| n as u32);
        let cloid = cid_u32
            .and_then(|c| cid_map.lock().get(&c).cloned())
            .or_else(|| owned_orders.lock().get(&oid).map(|x| x.1.clone()))
            .unwrap_or_else(|| cid_u32.map(|c| c.to_string()).unwrap_or_default());
        let side = match data.get("S").and_then(|v| v.as_str()) {
            Some("Ask") => Side::Sell,
            _ => Side::Buy,
        };
        let status_str = data.get("X").and_then(|v| v.as_str()).unwrap_or("");
        let status = map_backpack_status(status_str, ev_type);
        let order_px = j_f64(data.get("p"));
        let qty_total = j_f64(data.get("q")).abs();
        let cum_filled = j_f64(data.get("z")).abs();
        let cum_quote = j_f64(data.get("Z")).abs();
        let avg_px = if cum_filled > 1e-12 && cum_quote > 0.0 {
            Some(cum_quote / cum_filled)
        } else {
            None
        };
        let now = now_us();
        let exch_ts = data.get("T").or_else(|| data.get("E")).and_then(|v| v.as_i64()).unwrap_or(now);

        if ev_type == "orderFill" {
            let fill_qty = j_f64(data.get("l")).abs();
            let fill_px = j_f64(data.get("L"));
            if fill_qty > 0.0 && fill_px > 0.0 {
                let trade_id = data
                    .get("t")
                    .and_then(|v| v.as_u64().map(|n| n.to_string()).or_else(|| v.as_str().map(|s| s.to_string())))
                    .unwrap_or_else(|| format!("{oid}:{cum_filled:.8}"));
                if deduper.lock().insert_if_new(trade_id.clone()) {
                    let is_maker = data.get("m").and_then(|v| v.as_bool()).unwrap_or(false);
                    let fee_usd = j_f64(data.get("n")).abs();
                    let _ = private_tx.send(PrivateEvent::Fill(FillEvent {
                        venue: VenueId::Backpack,
                        symbol: canon.clone(),
                        order_id: oid.clone(),
                        client_order_id: cloid.clone(),
                        trade_id,
                        side,
                        qty_delta: fill_qty,
                        price: fill_px,
                        fee_usd,
                        is_maker,
                        exchange_ts_us: exch_ts,
                        recv_ts_us: now,
                    }));
                }
            }
        }

        if matches!(
            status,
            OrderStatus::Filled | OrderStatus::Canceled | OrderStatus::Rejected
        ) {
            owned_orders.lock().remove(&oid);
        }

        if !oid.is_empty() {
            let reason = data.get("R").and_then(|v| v.as_str()).map(|s| s.to_string());
            let _ = private_tx.send(PrivateEvent::OrderUpdate(OrderUpdateEvent {
                venue: VenueId::Backpack,
                symbol: canon,
                order_id: oid,
                client_order_id: cloid,
                side,
                status,
                price: order_px,
                orig_qty: qty_total,
                filled_qty: cum_filled,
                avg_px,
                reason,
                recv_ts_us: now,
            }));
        }
    }

    None
}

fn map_backpack_status(status_str: &str, ev_type: &str) -> OrderStatus {
    match status_str {
        "New" => OrderStatus::Open,
        "PartiallyFilled" => OrderStatus::PartiallyFilled,
        "Filled" => OrderStatus::Filled,
        "Cancelled" | "Expired" => OrderStatus::Canceled,
        _ => match ev_type {
            "orderAccepted" | "orderModified" => OrderStatus::Open,
            "orderCancelled" | "orderExpired" => OrderStatus::Canceled,
            "orderFill" => OrderStatus::PartiallyFilled,
            _ => OrderStatus::Unknown,
        },
    }
}

fn parse_backpack_order_ack(
    val: &Value,
    cloid: String,
    is_post_only: bool,
    rtt_us: i64,
) -> SubmitOutcome {
    let oid = val
        .get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let st_str = val.get("status").and_then(|v| v.as_str()).unwrap_or("");
    let exec_qty = j_f64(val.get("executedQuantity")).abs();
    let exec_quote = j_f64(val.get("executedQuoteQuantity")).abs();
    let avg_px = if exec_qty > 1e-12 && exec_quote > 0.0 {
        Some(exec_quote / exec_qty)
    } else {
        let p = j_f64(val.get("price"));
        if exec_qty > 1e-12 && p > 0.0 {
            Some(p)
        } else {
            None
        }
    };
    let status = match st_str {
        "New" => OrderStatus::Open,
        "PartiallyFilled" => OrderStatus::PartiallyFilled,
        "Filled" => OrderStatus::Filled,
        "Expired" | "Cancelled" if is_post_only && exec_qty <= 1e-12 => OrderStatus::WouldCross,
        "Expired" | "Cancelled" => OrderStatus::Canceled,
        _ => {
            if oid.is_some() {
                OrderStatus::Open
            } else {
                OrderStatus::Rejected
            }
        }
    };
    SubmitOutcome {
        status,
        order_id: oid,
        client_order_id: cloid,
        filled_qty: exec_qty,
        avg_px,
        rate_limited: false,
        err: if status == OrderStatus::WouldCross {
            Some("would_cross".into())
        } else if status == OrderStatus::Rejected {
            Some(format!("backpack ack: {val}"))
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
                if p.is_finite() && p > 0.0 && q.is_finite() && q >= 0.0 {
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
    fn test_backpack_canonical_symbol() {
        assert_eq!(backpack_canonical_symbol("SOL_USDC_PERP"), "SOL");
        assert_eq!(backpack_canonical_symbol("BTC_USDC_PERP"), "BTC");
        assert_eq!(backpack_canonical_symbol("kPEPE_USDC_PERP"), "KPEPE");
        assert_eq!(backpack_canonical_symbol("kBONK_USDC_PERP"), "KBONK");
        assert_eq!(backpack_canonical_symbol("kSHIB_USDC_PERP"), "KSHIB");
        assert_eq!(backpack_canonical_symbol("NVDA.US_USDC_PERP"), "NVDA");
        assert_eq!(backpack_canonical_symbol("SPCX.US_USDC_PERP"), "SPCX");
        assert!(backpack_is_us_equity("NVDA.US_USDC_PERP"));
        assert!(!backpack_is_us_equity("SOL_USDC_PERP"));
    }

    #[test]
    fn test_backpack_order_ack_parsing() {
        // PostOnly crossing -> Expired with 0 fill -> WouldCross
        let crossed = json!({
            "id": "111",
            "status": "Expired",
            "executedQuantity": "0",
            "executedQuoteQuantity": "0"
        });
        let out = parse_backpack_order_ack(&crossed, "arb-1".into(), true, 12_000);
        assert_eq!(out.status, OrderStatus::WouldCross);

        // IOC filled -> Filled with exact VWAP
        let ioc = json!({
            "id": "222",
            "status": "Filled",
            "executedQuantity": "2.5",
            "executedQuoteQuantity": "250.5"
        });
        let out2 = parse_backpack_order_ack(&ioc, "arb-2".into(), false, 8_000);
        assert_eq!(out2.status, OrderStatus::Filled);
        assert!((out2.filled_qty - 2.5).abs() < 1e-9);
        assert!((out2.avg_px.unwrap() - 100.2).abs() < 1e-9);
    }

    #[test]
    fn test_backpack_ws_order_fill_event() {
        let books: SharedBooks = Arc::new(parking_lot::RwLock::new(HashMap::new()));
        let (mtx, _mrx) = mpsc::unbounded_channel();
        let (ptx, mut prx) = mpsc::unbounded_channel();
        let deduper = Arc::new(Mutex::new(FillDeduper::new(128)));
        let owned = Arc::new(Mutex::new(HashMap::new()));
        let cid_map = Arc::new(Mutex::new(HashMap::new()));
        cid_map.lock().insert(42u32, "arb-carry-99".into());
        let mut map = HashMap::new();
        map.insert("SOL_USDC_PERP".into(), "SOL".into());

        let msg = json!({
            "stream": "account.orderUpdate",
            "data": {
                "e": "orderFill",
                "s": "SOL_USDC_PERP",
                "c": 42,
                "S": "Ask",
                "i": "998877",
                "t": 1234567,
                "l": "1.5",
                "L": "62.10",
                "z": "1.5",
                "q": "1.5",
                "X": "Filled",
                "m": true,
                "n": "0.01863"
            }
        });
        assert!(handle_backpack_ws_msg(&msg, &map, &books, &mtx, &ptx, &deduper, &owned, &cid_map).is_none());
        match prx.try_recv().unwrap() {
            PrivateEvent::Fill(f) => {
                assert_eq!(f.venue, VenueId::Backpack);
                assert_eq!(f.symbol, "SOL");
                assert_eq!(f.side, Side::Sell);
                assert_eq!(f.client_order_id, "arb-carry-99");
                assert!((f.qty_delta - 1.5).abs() < 1e-9);
                assert!((f.price - 62.10).abs() < 1e-9);
                assert!(f.is_maker);
            }
            other => panic!("expected Fill, got {other:?}"),
        }
    }
}
