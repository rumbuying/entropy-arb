pub mod signer;

use crate::popdex::signer::{
    decode_order_cancel_logs, decode_order_create_logs, encode_approve_agent, encode_bytes32_ascii,
    encode_cancel_all_orders, encode_cancel_order, encode_place_order, encode_replace_agent,
    encode_update_leverage, fixed18_from_decimal_str, pack_order_params, parse_eth_address,
    sanitize_client_order_id, snap_to_step_fixed18, ACCOUNT_CONTRACT, CAT_FUTURES,
    DEFAULT_PRECOMPILE_GAS_LIMIT, ORDER_CONTRACT, ORDER_TYPE_LIMIT, SIDE_BUY, SIDE_SELL, TIF_IOC,
    TIF_POST_ONLY, USER_CONFIG_CONTRACT, ZERO_ADDRESS,
};
pub use crate::popdex::signer::{NonceParity, PopDexSigner, POPDEX_MAINNET_CHAIN_ID};
use crate::traits::{
    ExchangeAdapter, FillDeduper, MakerOrderReq, MarketEvent, ModifyOrderReq, PrivateEvent,
    SharedBooks, SharedSpecs, SubmitOutcome, TakerOrderReq, TakerOutcome,
};
use anyhow::{anyhow, Result};
use arb_core::{
    now_us, AccountSnapshot, FillEvent, FundingUpdate, InstrumentSpec, OrderBook, OrderStatus,
    OrderUpdateEvent, Side, VenueId, VenuePosition,
};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use parking_lot::{Mutex, RwLock};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};

pub const POPDEX_REST_URL: &str = "https://api.popdex.xyz";
pub const POPDEX_RPC_URL: &str = "https://api.popdex.xyz/api/v1/web3/rpc";
pub const POPDEX_WS_URL: &str = "wss://ws.popdex.xyz/v1/ws/public";
pub const POPDEX_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// Default VIP0 fees on PopDEX Futures (Maker 1.0bp, Taker 3.2bp), refreshed from `/api/v1/config/fee-rate`.
const DEFAULT_MAKER_FEE_BPS: f64 = 1.0;
const DEFAULT_TAKER_FEE_BPS: f64 = 3.2;

/// Local proactive write pacer (leaves plenty of room under PopDEX's 1200 weight/min/IP limit).
const POPDEX_WRITE_WINDOW_SEC: u64 = 10;
const POPDEX_MAX_WRITES_10S: usize = 35;

#[derive(Debug, Clone)]
struct PopDexSymbolMeta {
    symbol_id: u16,
    venue_symbol: String,
    tick_18: u128,
    lot_18: u128,
}

#[derive(Debug, Clone)]
pub struct PopDexTicker {
    pub symbol: String,
    pub bid1: f64,
    pub ask1: f64,
    pub mark_price: f64,
    pub funding_rate_1h: f64,
    pub turnover_24h: f64,
}

fn parse_f64_val(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn decimals_from_step_str(s: &str) -> u32 {
    let trimmed = s.trim();
    if let Some((_, frac)) = trimmed.split_once('.') {
        frac.trim_end_matches('0').len() as u32
    } else {
        0
    }
}

fn map_popdex_order_status(status: &str, cancel_reason: Option<&str>) -> OrderStatus {
    match status {
        "WaitToSend" | "PendingNew" => OrderStatus::PendingNew,
        "PendingCancel" => OrderStatus::PendingCancel,
        "NewAccept" => OrderStatus::Open,
        "PartiallyFilled" => OrderStatus::PartiallyFilled,
        "FullyFilled" => OrderStatus::Filled,
        "Cancelled" | "PartiallyFilledCancelled" => OrderStatus::Canceled,
        "Rejected" => {
            if cancel_reason == Some("PostOnlyWouldTrade") {
                OrderStatus::WouldCross
            } else {
                OrderStatus::Rejected
            }
        }
        _ => OrderStatus::Unknown,
    }
}

pub fn build_popdex_http_client(timeout_sec: u64) -> Result<Client> {
    Ok(Client::builder()
        .user_agent(POPDEX_USER_AGENT)
        .timeout(Duration::from_secs(timeout_sec))
        .pool_max_idle_per_host(8)
        .tcp_nodelay(true)
        .build()?)
}

/// Paginated fetch of all PopDEX Futures tickers (includes live 1h `fundingRate`, BBO, markPrice, turnover24h).
pub async fn fetch_popdex_all_tickers(http: &Client) -> Result<Vec<PopDexTicker>> {
    let mut out = Vec::with_capacity(128);
    let mut seen = HashSet::new();
    let mut cursor = "0".to_string();

    for _ in 0..20 {
        let url = format!("{POPDEX_REST_URL}/api/v1/market/tickers");
        let resp = http
            .get(&url)
            .query(&[("category", "Futures"), ("cursor", cursor.as_str())])
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(anyhow!("PopDEX tickers HTTP {}", resp.status()));
        }
        let body: Value = resp.json().await?;
        let code = body.get("code").and_then(|v| v.as_str()).unwrap_or("");
        if code != "200" {
            let msg = body.get("msg").and_then(|v| v.as_str()).unwrap_or("unknown");
            return Err(anyhow!("PopDEX tickers error {code}: {msg}"));
        }
        let rows = body
            .get("data")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if rows.is_empty() {
            break;
        }
        let mut added = 0usize;
        for row in &rows {
            let sym = row
                .get("symbol")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_uppercase();
            if sym.is_empty() || !seen.insert(sym.clone()) {
                continue;
            }
            let status = row
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("Trading");
            if !status.eq_ignore_ascii_case("Trading") && !status.is_empty() {
                continue;
            }
            out.push(PopDexTicker {
                symbol: sym,
                bid1: parse_f64_val(row.get("bid1Price")),
                ask1: parse_f64_val(row.get("ask1Price")),
                mark_price: parse_f64_val(row.get("markPrice")),
                funding_rate_1h: parse_f64_val(row.get("fundingRate")),
                turnover_24h: parse_f64_val(row.get("turnover24h")),
            });
            added += 1;
        }
        let next_cursor = body
            .get("cursor")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if next_cursor.is_empty() || next_cursor == cursor || added == 0 {
            break;
        }
        cursor = next_cursor;
    }
    Ok(out)
}

/// Fetch historical 1h funding rates for a PopDEX symbol (newest first, up to `limit` <= 100).
pub async fn fetch_popdex_funding_history(
    http: &Client,
    venue_symbol: &str,
    limit: usize,
) -> Result<Vec<f64>> {
    let url = format!("{POPDEX_REST_URL}/api/v1/market/history/funding-rate");
    let lim = limit.clamp(1, 100).to_string();
    let resp = http
        .get(&url)
        .query(&[("symbol", venue_symbol), ("limit", lim.as_str())])
        .send()
        .await?;
    if !resp.status().is_success() {
        return Err(anyhow!("PopDEX funding history HTTP {}", resp.status()));
    }
    let body: Value = resp.json().await?;
    let code = body.get("code").and_then(|v| v.as_str()).unwrap_or("");
    if code != "200" {
        return Err(anyhow!("PopDEX funding history code {code}"));
    }
    let rows = body
        .get("data")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut stamped: Vec<(i64, f64)> = Vec::with_capacity(rows.len());
    for r in rows {
        let rate = parse_f64_val(r.get("fundingRate"));
        let ts = parse_f64_val(r.get("fundingRateTimestamp")) as i64;
        if rate.is_finite() {
            stamped.push((ts, rate));
        }
    }
    // Sort newest first so first 24 entries are always the most recent 24h
    stamped.sort_by(|a, b| b.0.cmp(&a.0));
    Ok(stamped.into_iter().map(|(_, r)| r).collect())
}

pub struct PopDexAdapter {
    http: Client,
    rpc_http: Client,
    signer: Option<Arc<PopDexSigner>>,
    books: SharedBooks,
    specs: SharedSpecs,
    /// canonical symbol (e.g. "STRK") -> PopDexSymbolMeta
    sym_meta: Arc<RwLock<HashMap<String, PopDexSymbolMeta>>>,
    /// venue symbol (e.g. "STRKUSDT") -> canonical symbol ("STRK")
    venue_to_canon: Arc<RwLock<HashMap<String, String>>>,
    public_ready: Arc<AtomicBool>,
    private_ready: Arc<AtomicBool>,
    taker_waiters: Arc<Mutex<HashMap<String, oneshot::Sender<OrderUpdateEvent>>>>,
    write_window: Mutex<VecDeque<Instant>>,
    rpc_req_id: AtomicU64,
}

impl PopDexAdapter {
    pub fn new(
        signer: Option<Arc<PopDexSigner>>,
        books: SharedBooks,
        specs: SharedSpecs,
    ) -> Result<Self> {
        let http = build_popdex_http_client(12)?;
        let rpc_http = build_popdex_http_client(15)?;
        Ok(Self {
            http,
            rpc_http,
            signer,
            books,
            specs,
            sym_meta: Arc::new(RwLock::new(HashMap::new())),
            venue_to_canon: Arc::new(RwLock::new(HashMap::new())),
            public_ready: Arc::new(AtomicBool::new(false)),
            private_ready: Arc::new(AtomicBool::new(false)),
            taker_waiters: Arc::new(Mutex::new(HashMap::new())),
            write_window: Mutex::new(VecDeque::with_capacity(64)),
            rpc_req_id: AtomicU64::new(1),
        })
    }

    pub fn has_signer(&self) -> bool {
        self.signer.is_some()
    }

    /// Fetch `/api/v1/config/symbols?category=Futures` and populate `specs` + exact fixed-18 step metadata.
    pub async fn load_markets(&self, pairs: &[(String, Option<String>)]) -> Result<usize> {
        let url = format!("{POPDEX_REST_URL}/api/v1/config/symbols");
        let resp = self
            .http
            .get(&url)
            .query(&[("category", "Futures")])
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(anyhow!("PopDEX config/symbols HTTP {}", resp.status()));
        }
        let body: Value = resp.json().await?;
        let code = body.get("code").and_then(|v| v.as_str()).unwrap_or("");
        if code != "200" {
            let msg = body.get("msg").and_then(|v| v.as_str()).unwrap_or("unknown");
            return Err(anyhow!("PopDEX config/symbols error {code}: {msg}"));
        }
        let rows = body
            .get("data")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        // Build lookup by uppercase PopDEX symbol name (e.g. "BTCUSDT") AND by baseToken (e.g. "BTC").
        let mut by_sym: HashMap<String, Value> = HashMap::new();
        let mut by_base: HashMap<String, Value> = HashMap::new();
        for row in rows {
            let status = row
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("Trading");
            if !status.eq_ignore_ascii_case("Trading") {
                continue;
            }
            if let Some(s) = row.get("symbol").and_then(|v| v.as_str()) {
                by_sym.insert(s.trim().to_uppercase(), row.clone());
            }
            if let Some(b) = row.get("baseToken").and_then(|v| v.as_str()) {
                by_base
                    .entry(b.trim().to_uppercase())
                    .or_insert(row);
            }
        }

        // Best-effort VIP0 fee rate lookup for BTCUSDT (shared across standard futures; individual overrides if needed)
        let (mut maker_bps, mut taker_bps) = (DEFAULT_MAKER_FEE_BPS, DEFAULT_TAKER_FEE_BPS);
        if let Ok(fr_resp) = self
            .http
            .get(format!("{POPDEX_REST_URL}/api/v1/config/fee-rate"))
            .query(&[("category", "Futures"), ("symbol", "BTCUSDT")])
            .send()
            .await
        {
            if let Ok(fr_body) = fr_resp.json::<Value>().await {
                if let Some(rates) = fr_body
                    .get("data")
                    .and_then(|d| d.as_array())
                    .and_then(|a| a.first())
                    .and_then(|r| r.get("feeRates"))
                    .and_then(|f| f.as_array())
                {
                    if let Some(vip0) = rates
                        .iter()
                        .find(|r| r.get("vipLevel").and_then(|v| v.as_str()) == Some("0"))
                        .or_else(|| rates.first())
                    {
                        let mk = parse_f64_val(vip0.get("makerFeeRate")) * 10_000.0;
                        let tk = parse_f64_val(vip0.get("takerFeeRate")) * 10_000.0;
                        if mk >= 0.0 && tk > 0.0 {
                            maker_bps = mk;
                            taker_bps = tk;
                        }
                    }
                }
            }
        }

        let mut loaded = 0usize;
        for (canon, override_sym) in pairs {
            let cu = canon.trim().to_uppercase();
            let candidates: Vec<String> = if let Some(ov) = override_sym {
                vec![ov.trim().to_uppercase()]
            } else {
                vec![
                    format!("{cu}USDT"),
                    format!("1000{cu}USDT"),
                    format!("{cu}USDC"),
                ]
            };
            let matched = candidates
                .iter()
                .find_map(|c| by_sym.get(c))
                .or_else(|| by_base.get(&cu));
            let Some(row) = matched else {
                continue;
            };
            let venue_sym = row
                .get("symbol")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_uppercase();
            let symbol_id: u16 = row
                .get("symbolId")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .or_else(|| row.get("symbolId").and_then(|v| v.as_u64()).map(|n| n as u16))
                .unwrap_or(0);
            if venue_sym.is_empty() || symbol_id == 0 {
                continue;
            }
            let tick_str = row
                .get("tickSize")
                .and_then(|v| v.as_str())
                .unwrap_or("0.01");
            let lot_str = row
                .get("lotSize")
                .and_then(|v| v.as_str())
                .unwrap_or("0.001");
            let tick_18 = match fixed18_from_decimal_str(tick_str) {
                Ok(v) if v > 0 => v,
                _ => continue,
            };
            let lot_18 = match fixed18_from_decimal_str(lot_str) {
                Ok(v) if v > 0 => v,
                _ => continue,
            };
            let tick_size = parse_f64_val(row.get("tickSize"));
            let step_size = parse_f64_val(row.get("lotSize"));
            let price_decimals = row
                .get("pricePrecision")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or_else(|| decimals_from_step_str(tick_str));
            let size_decimals = row
                .get("baseTokenPrecision")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or_else(|| decimals_from_step_str(lot_str));
            let min_base = parse_f64_val(row.get("minQty")).max(step_size);
            let min_notional = parse_f64_val(row.get("minNotional")).max(5.0);
            let max_leverage = parse_f64_val(row.get("maxLeverage"))
                .max(parse_f64_val(row.get("defaultLeverage")))
                .max(5.0);

            let spec = InstrumentSpec {
                venue: VenueId::PopDex,
                symbol: cu.clone(),
                venue_symbol: venue_sym.clone(),
                market_id: symbol_id as i64,
                price_decimals,
                size_decimals,
                tick_size,
                step_size,
                min_base,
                min_notional,
                maker_fee_bps: maker_bps,
                taker_fee_bps: taker_bps,
                max_leverage,
                use_hl_sigfig: false,
                tick_tiers: Vec::new(),
            };
            self.specs.write().insert((VenueId::PopDex, cu.clone()), spec);
            self.sym_meta.write().insert(
                cu.clone(),
                PopDexSymbolMeta {
                    symbol_id,
                    venue_symbol: venue_sym.clone(),
                    tick_18,
                    lot_18,
                },
            );
            self.venue_to_canon.write().insert(venue_sym, cu);
            loaded += 1;
        }
        info!(
            "[popdex] loaded {loaded}/{} futures markets (maker={:.2}bp taker={:.2}bp)",
            pairs.len(),
            maker_bps,
            taker_bps
        );
        Ok(loaded)
    }

    /// Spawn the unified PopDEX WebSocket (`books5` + private `order`/`fill` when signer is configured).
    pub fn start_streams(
        self: &Arc<Self>,
        market_tx: mpsc::UnboundedSender<MarketEvent>,
        private_tx: mpsc::UnboundedSender<PrivateEvent>,
        shutdown: watch::Receiver<bool>,
    ) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            this.ws_loop(market_tx, private_tx, shutdown).await;
        });
    }

    async fn ws_loop(
        &self,
        market_tx: mpsc::UnboundedSender<MarketEvent>,
        private_tx: mpsc::UnboundedSender<PrivateEvent>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let mut backoff_ms = 1000u64;
        let mut fill_deduper = FillDeduper::new(2048);

        while !*shutdown.borrow() {
            let venue_syms: Vec<String> = self
                .sym_meta
                .read()
                .values()
                .map(|m| m.venue_symbol.clone())
                .collect();
            if venue_syms.is_empty() {
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
            match tokio_tungstenite::connect_async(POPDEX_WS_URL).await {
                Ok((ws, _)) => {
                    backoff_ms = 1000;
                    let (mut write, mut read) = ws.split();

                    // Subscribe books5 in batches of 20 (stays well below 4,096 byte payload limit)
                    let mut sub_ok = true;
                    for chunk in venue_syms.chunks(20) {
                        let args: Vec<Value> = chunk
                            .iter()
                            .map(|s| {
                                json!({
                                    "category": "Futures",
                                    "topic": "books5",
                                    "symbol": s,
                                })
                            })
                            .collect();
                        let msg = json!({ "op": "subscribe", "args": args }).to_string();
                        if write.send(Message::Text(msg)).await.is_err() {
                            sub_ok = false;
                            break;
                        }
                    }

                    // Subscribe private order & fill channels (no auth handshake needed on PopDEX!)
                    let has_wallet = if let Some(signer) = &self.signer {
                        let wallet = signer.main_address_hex();
                        let priv_msg = json!({
                            "op": "subscribe",
                            "args": [
                                { "walletId": wallet, "topic": "order" },
                                { "walletId": wallet, "topic": "fill" }
                            ]
                        })
                        .to_string();
                        if write.send(Message::Text(priv_msg)).await.is_err() {
                            sub_ok = false;
                        }
                        true
                    } else {
                        false
                    };

                    if !sub_ok {
                        warn!("[popdex] WS subscribe failed, reconnecting");
                        continue;
                    }

                    self.public_ready.store(true, Ordering::SeqCst);
                    let _ = market_tx.send(MarketEvent::StreamUp(VenueId::PopDex));
                    if has_wallet {
                        self.private_ready.store(true, Ordering::SeqCst);
                        let _ = private_tx.send(PrivateEvent::StreamReady(VenueId::PopDex));
                    }
                    info!(
                        "[popdex] WS connected ({} books5 subs, private={})",
                        venue_syms.len(),
                        has_wallet
                    );

                    let mut ping_iv = tokio::time::interval(Duration::from_secs(25));
                    ping_iv.tick().await; // consume immediate first tick
                    let mut last_rx = Instant::now();

                    loop {
                        tokio::select! {
                            _ = shutdown.changed() => {
                                if *shutdown.borrow() { break; }
                            }
                            _ = ping_iv.tick() => {
                                if last_rx.elapsed() > Duration::from_secs(75) {
                                    warn!("[popdex] WS silent for >75s, reconnecting");
                                    break;
                                }
                                // Official PopDEX heartbeat is literal text "ping" -> server replies "pong"
                                if write.send(Message::Text("ping".to_string())).await.is_err() {
                                    break;
                                }
                            }
                            frame = read.next() => {
                                match frame {
                                    Some(Ok(Message::Text(txt))) => {
                                        last_rx = Instant::now();
                                        let trimmed = txt.trim();
                                        if trimmed == "pong" || trimmed.is_empty() {
                                            continue;
                                        }
                                        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
                                            self.handle_ws_message(&v, &market_tx, &private_tx, &mut fill_deduper);
                                        }
                                    }
                                    Some(Ok(Message::Ping(p))) => {
                                        last_rx = Instant::now();
                                        let _ = write.send(Message::Pong(p)).await;
                                    }
                                    Some(Ok(Message::Pong(_))) => {
                                        last_rx = Instant::now();
                                    }
                                    Some(Ok(Message::Close(_))) | None => {
                                        warn!("[popdex] WS closed by remote");
                                        break;
                                    }
                                    Some(Err(e)) => {
                                        warn!("[popdex] WS read error: {e}");
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }

                    self.public_ready.store(false, Ordering::SeqCst);
                    self.private_ready.store(false, Ordering::SeqCst);
                    let _ = market_tx.send(MarketEvent::StreamDown(VenueId::PopDex));
                    if has_wallet {
                        let _ = private_tx.send(PrivateEvent::StreamDown(VenueId::PopDex));
                    }
                }
                Err(e) => {
                    warn!("[popdex] WS connect failed: {e}");
                }
            }
            if *shutdown.borrow() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            backoff_ms = (backoff_ms * 2).min(15_000);
        }
    }

    fn handle_ws_message(
        &self,
        v: &Value,
        market_tx: &mpsc::UnboundedSender<MarketEvent>,
        private_tx: &mpsc::UnboundedSender<PrivateEvent>,
        fill_deduper: &mut FillDeduper,
    ) {
        // Ignore subscribe/unsubscribe acks
        if v.get("event").is_some() {
            return;
        }
        let topic = v
            .get("arg")
            .and_then(|a| a.get("topic"))
            .and_then(|t| t.as_str())
            .unwrap_or("");
        let recv_ts = now_us();

        match topic {
            "books1" | "books5" | "books50" => {
                let venue_sym = v
                    .get("arg")
                    .and_then(|a| a.get("symbol"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_uppercase();
                let canon = match self.venue_to_canon.read().get(&venue_sym).cloned() {
                    Some(c) => c,
                    None => return,
                };
                let Some(data) = v.get("data") else {
                    return;
                };
                let parse_levels = |key: &str| -> Vec<(f64, f64)> {
                    data.get(key)
                        .and_then(|a| a.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|lvl| {
                                    let row = lvl.as_array()?;
                                    let px = parse_f64_val(row.first());
                                    let sz = parse_f64_val(row.get(1));
                                    if px > 0.0 && sz > 0.0 {
                                        Some((px, sz))
                                    } else {
                                        None
                                    }
                                })
                                .collect()
                        })
                        .unwrap_or_default()
                };
                let bids = parse_levels("b");
                let asks = parse_levels("a");
                if bids.is_empty() && asks.is_empty() {
                    return;
                }
                let ex_ts_ms = parse_f64_val(data.get("ts").or_else(|| v.get("ts"))) as u64;
                {
                    let mut guard = self.books.write();
                    let book = guard
                        .entry((VenueId::PopDex, canon.clone()))
                        .or_insert_with(OrderBook::new);
                    book.apply_snapshot(bids, asks, ex_ts_ms);
                }
                let _ = market_tx.send(MarketEvent::BookUpdated {
                    venue: VenueId::PopDex,
                    symbol: canon,
                    recv_ts_us: recv_ts,
                });
            }
            "ticker" => {
                let venue_sym = v
                    .get("arg")
                    .and_then(|a| a.get("symbol"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_uppercase();
                let canon = match self.venue_to_canon.read().get(&venue_sym).cloned() {
                    Some(c) => c,
                    None => return,
                };
                if let Some(data) = v.get("data") {
                    let rate = parse_f64_val(data.get("fundingRate"));
                    let mark = parse_f64_val(data.get("markPrice"));
                    let _ = market_tx.send(MarketEvent::Funding(FundingUpdate {
                        venue: VenueId::PopDex,
                        symbol: canon,
                        hourly_rate: rate,
                        mark_px: if mark > 0.0 { Some(mark) } else { None },
                        recv_ts_us: recv_ts,
                    }));
                }
            }
            "fill" => {
                let Some(rows) = v.get("data").and_then(|d| d.as_array()) else {
                    return;
                };
                for row in rows {
                    if row.get("category").and_then(|c| c.as_str()) != Some("Futures") {
                        continue;
                    }
                    let exec_id = row
                        .get("execId")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    if exec_id.is_empty() || !fill_deduper.insert_if_new(exec_id.clone()) {
                        continue;
                    }
                    let venue_sym = row
                        .get("symbol")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_uppercase();
                    let canon = self
                        .venue_to_canon
                        .read()
                        .get(&venue_sym)
                        .cloned()
                        .unwrap_or_else(|| venue_sym.trim_end_matches("USDT").to_string());
                    let side = match row.get("side").and_then(|s| s.as_str()) {
                        Some("Buy") | Some("buy") => Side::Buy,
                        _ => Side::Sell,
                    };
                    let qty_delta = parse_f64_val(row.get("execQty"));
                    let price = parse_f64_val(row.get("execPrice"));
                    if qty_delta <= 0.0 || price <= 0.0 {
                        continue;
                    }
                    let fee_usd = row
                        .get("feeDetail")
                        .and_then(|f| f.as_array())
                        .map(|arr| {
                            arr.iter()
                                .map(|item| parse_f64_val(item.get("fee")))
                                .sum::<f64>()
                        })
                        .unwrap_or(0.0);
                    let is_maker = row
                        .get("tradeScope")
                        .and_then(|s| s.as_str())
                        .map(|s| s.eq_ignore_ascii_case("Maker"))
                        .unwrap_or(false);
                    let ex_ts_ms = parse_f64_val(row.get("updatedAt").or_else(|| row.get("createdAt"))) as i64;
                    let _ = private_tx.send(PrivateEvent::Fill(FillEvent {
                        venue: VenueId::PopDex,
                        symbol: canon,
                        order_id: row
                            .get("orderId")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string(),
                        client_order_id: row
                            .get("clientOid")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string(),
                        trade_id: exec_id,
                        side,
                        qty_delta,
                        price,
                        fee_usd,
                        is_maker,
                        exchange_ts_us: ex_ts_ms * 1000,
                        recv_ts_us: recv_ts,
                    }));
                }
            }
            "order" => {
                let Some(rows) = v.get("data").and_then(|d| d.as_array()) else {
                    return;
                };
                for row in rows {
                    if row.get("category").and_then(|c| c.as_str()) != Some("Futures") {
                        continue;
                    }
                    let venue_sym = row
                        .get("symbol")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_uppercase();
                    let canon = self
                        .venue_to_canon
                        .read()
                        .get(&venue_sym)
                        .cloned()
                        .unwrap_or_else(|| venue_sym.trim_end_matches("USDT").to_string());
                    let side = match row.get("side").and_then(|s| s.as_str()) {
                        Some("Buy") | Some("buy") => Side::Buy,
                        _ => Side::Sell,
                    };
                    let status_str = row.get("status").and_then(|s| s.as_str()).unwrap_or("");
                    let cancel_reason = row.get("cancelReason").and_then(|s| s.as_str());
                    let status = map_popdex_order_status(status_str, cancel_reason);
                    let order_id = row
                        .get("orderId")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    let client_order_id = row
                        .get("clientOid")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string();
                    let avg_raw = parse_f64_val(row.get("avgDealPrice"));
                    let upd = OrderUpdateEvent {
                        venue: VenueId::PopDex,
                        symbol: canon,
                        order_id: order_id.clone(),
                        client_order_id: client_order_id.clone(),
                        side,
                        status,
                        price: parse_f64_val(row.get("price")),
                        orig_qty: parse_f64_val(row.get("qty")),
                        filled_qty: parse_f64_val(row.get("filledQty")),
                        avg_px: if avg_raw > 0.0 { Some(avg_raw) } else { None },
                        reason: cancel_reason.map(|s| s.to_string()),
                        recv_ts_us: recv_ts,
                    };
                    if upd.status.is_terminal() {
                        let mut waiters = self.taker_waiters.lock();
                        if !client_order_id.is_empty() {
                            if let Some(tx) = waiters.remove(&client_order_id) {
                                let _ = tx.send(upd.clone());
                            }
                        }
                        if !order_id.is_empty() {
                            if let Some(tx) = waiters.remove(&order_id) {
                                let _ = tx.send(upd.clone());
                            }
                        }
                    }
                    let _ = private_tx.send(PrivateEvent::OrderUpdate(upd));
                }
            }
            _ => {}
        }
    }

    fn record_write_slot(&self) -> bool {
        let now = Instant::now();
        let mut w = self.write_window.lock();
        while let Some(&front) = w.front() {
            if now.duration_since(front) >= Duration::from_secs(POPDEX_WRITE_WINDOW_SEC) {
                w.pop_front();
            } else {
                break;
            }
        }
        if w.len() >= POPDEX_MAX_WRITES_10S {
            return false;
        }
        w.push_back(now);
        true
    }

    async fn rpc_call(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.rpc_req_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id.to_string(),
            "method": method,
            "params": params,
        });
        let resp = self
            .rpc_http
            .post(POPDEX_RPC_URL)
            .json(&payload)
            .send()
            .await?;
        let status = resp.status();
        if status.as_u16() == 429 {
            return Err(anyhow!("RATE_LIMIT: PopDEX RPC HTTP 429"));
        }
        if !status.is_success() {
            return Err(anyhow!("PopDEX RPC HTTP {status}"));
        }
        let body: Value = resp.json().await?;
        if let Some(err) = body.get("error") {
            let code = err.get("code").and_then(|v| v.as_i64()).unwrap_or(0);
            let msg = err
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("rpc error");
            return Err(anyhow!("RPC {code}: {msg}"));
        }
        Ok(body.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Sign a Legacy EIP-155 call to a Core precompile, broadcast via `eth_sendRawTransaction`,
    /// and wait for the instant-finality receipt.
    async fn send_precompile_tx(&self, to: &[u8; 20], data: &[u8]) -> Result<(String, Value)> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("PopDEX signer not configured"))?;
        if !self.record_write_slot() {
            return Err(anyhow!("RATE_LIMIT: PopDEX local write cap reached"));
        }
        let nonce = signer.next_agent_nonce();
        let (raw, _hash) = signer.sign_legacy_tx(nonce, 0, DEFAULT_PRECOMPILE_GAS_LIMIT, to, data)?;
        let raw_hex = format!("0x{}", hex::encode(&raw));
        let tx_hash_val = self
            .rpc_call("eth_sendRawTransaction", json!([raw_hex]))
            .await?;
        let tx_hash = tx_hash_val
            .as_str()
            .ok_or_else(|| anyhow!("missing txHash in eth_sendRawTransaction result"))?
            .to_string();

        // Poll receipt (Morph Tachyon has sub-second finality)
        let mut receipt = Value::Null;
        for attempt in 0..40 {
            let r = self
                .rpc_call("eth_getTransactionReceipt", json!([tx_hash]))
                .await;
            if let Ok(val) = r {
                if !val.is_null() && val.is_object() {
                    receipt = val;
                    break;
                }
            }
            let sleep_ms = if attempt < 10 { 80 } else { 200 };
            tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
        }
        if !receipt.is_object() {
            return Err(anyhow!("TIMEOUT: no receipt for tx {tx_hash}"));
        }
        let status_ok = receipt
            .get("status")
            .and_then(|v| v.as_str())
            .map(|s| s.eq_ignore_ascii_case("0x1"))
            .unwrap_or(false);
        if !status_ok {
            let reason = self
                .rpc_call("core_getTransactionFailure", json!([tx_hash]))
                .await
                .ok()
                .and_then(|v| {
                    v.get("message")
                        .and_then(|m| m.as_str())
                        .map(|s| s.to_string())
                })
                .unwrap_or_else(|| "tx reverted".to_string());
            return Err(anyhow!("TX_FAILED: {reason} (tx={tx_hash})"));
        }
        Ok((tx_hash, receipt))
    }

    /// Update leverage for a symbol via UserConfig precompile (best-effort; skips if no signer).
    pub async fn set_leverage(&self, symbol: &str, leverage: u8) -> Result<()> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("PopDEX signer not configured"))?;
        let cu = symbol.trim().to_uppercase();
        let meta = self
            .sym_meta
            .read()
            .get(&cu)
            .cloned()
            .ok_or_else(|| anyhow!("unknown PopDEX symbol {cu}"))?;
        let data = encode_update_leverage(&signer.main_address, leverage.max(1), meta.symbol_id);
        let _ = self.send_precompile_tx(&USER_CONFIG_CONTRACT, &data).await?;
        Ok(())
    }

    /// Query exact filled quantity & VWAP price for an order via `/order` with `/trade/fills` fallback.
    async fn fetch_order_fill_summary(&self, order_id: &str) -> Option<(f64, Option<f64>, OrderStatus)> {
        let wallet = self.signer.as_ref()?.main_address_hex();
        let url = format!("{POPDEX_REST_URL}/api/v1/account/{wallet}/order");
        if let Ok(resp) = self
            .http
            .get(&url)
            .query(&[("orderId", order_id)])
            .send()
            .await
        {
            if let Ok(body) = resp.json::<Value>().await {
                if body.get("code").and_then(|c| c.as_str()) == Some("200") {
                    if let Some(d) = body.get("data").filter(|v| v.is_object()) {
                        let filled = parse_f64_val(d.get("filledQty"));
                        let avg = parse_f64_val(d.get("avgDealPrice"));
                        let st = map_popdex_order_status(
                            d.get("status").and_then(|s| s.as_str()).unwrap_or(""),
                            d.get("cancelReason").and_then(|s| s.as_str()),
                        );
                        return Some((filled, if avg > 0.0 { Some(avg) } else { None }, st));
                    }
                }
            }
        }
        // Fallback: aggregate fills by orderId
        let fills_url = format!("{POPDEX_REST_URL}/api/v1/account/{wallet}/trade/fills");
        if let Ok(resp) = self
            .http
            .get(&fills_url)
            .query(&[("orderId", order_id), ("category", "Futures")])
            .send()
            .await
        {
            if let Ok(body) = resp.json::<Value>().await {
                if let Some(rows) = body.get("data").and_then(|d| d.as_array()) {
                    let mut qty_sum = 0.0;
                    let mut val_sum = 0.0;
                    for r in rows {
                        let q = parse_f64_val(r.get("execQty"));
                        let p = parse_f64_val(r.get("execPrice"));
                        if q > 0.0 && p > 0.0 {
                            qty_sum += q;
                            val_sum += q * p;
                        }
                    }
                    if qty_sum > 0.0 {
                        return Some((qty_sum, Some(val_sum / qty_sum), OrderStatus::Filled));
                    }
                }
            }
        }
        None
    }
}

#[async_trait]
impl ExchangeAdapter for PopDexAdapter {
    fn venue_id(&self) -> VenueId {
        VenueId::PopDex
    }

    fn supports_maker(&self) -> bool {
        true
    }

    fn is_ready_to_trade(&self) -> bool {
        self.signer.is_some()
            && self.public_ready.load(Ordering::Relaxed)
            && self.private_ready.load(Ordering::Relaxed)
    }

    fn rate_limit_remaining(&self) -> usize {
        let now = Instant::now();
        let mut w = self.write_window.lock();
        while let Some(&front) = w.front() {
            if now.duration_since(front) >= Duration::from_secs(POPDEX_WRITE_WINDOW_SEC) {
                w.pop_front();
            } else {
                break;
            }
        }
        POPDEX_MAX_WRITES_10S.saturating_sub(w.len())
    }

    async fn place_maker_alo(&self, req: MakerOrderReq) -> SubmitOutcome {
        let t0 = now_us();
        let clean_cloid = sanitize_client_order_id(&req.client_order_id);
        let Some(signer) = self.signer.as_ref() else {
            return SubmitOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                client_order_id: clean_cloid,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                err: Some("PopDEX signer not configured".into()),
                rtt_us: now_us() - t0,
            };
        };
        let cu = req.symbol.trim().to_uppercase();
        let Some(meta) = self.sym_meta.read().get(&cu).cloned() else {
            return SubmitOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                client_order_id: clean_cloid,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                err: Some(format!("unknown PopDEX symbol {cu}")),
                rtt_us: now_us() - t0,
            };
        };

        // Maker Buy rounds DOWN to stay passive; Maker Sell rounds UP to stay passive.
        let round_up = req.side == Side::Sell;
        let Ok((price_18, _)) = snap_to_step_fixed18(req.price, meta.tick_18, round_up) else {
            return SubmitOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                client_order_id: clean_cloid,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                err: Some(format!("invalid price {}", req.price)),
                rtt_us: now_us() - t0,
            };
        };
        let Ok((qty_18, _)) = snap_to_step_fixed18(req.qty, meta.lot_18, false) else {
            return SubmitOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                client_order_id: clean_cloid,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                err: Some(format!("invalid qty {}", req.qty)),
                rtt_us: now_us() - t0,
            };
        };
        if price_18 == 0 || qty_18 == 0 {
            return SubmitOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                client_order_id: clean_cloid,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                err: Some("rounded price or qty is zero".into()),
                rtt_us: now_us() - t0,
            };
        }
        let Ok(cloid_b32) = encode_bytes32_ascii(&clean_cloid) else {
            return SubmitOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                client_order_id: clean_cloid,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                err: Some("invalid clientOrderId".into()),
                rtt_us: now_us() - t0,
            };
        };
        let side_b = if req.side == Side::Buy { SIDE_BUY } else { SIDE_SELL };
        let params = pack_order_params(ORDER_TYPE_LIMIT, side_b, TIF_POST_ONLY, req.reduce_only);
        let data = encode_place_order(
            &signer.main_address,
            &cloid_b32,
            meta.symbol_id,
            &params,
            price_18,
            qty_18,
            0,
            &ZERO_ADDRESS,
            0,
        );

        match self.send_precompile_tx(&ORDER_CONTRACT, &data).await {
            Ok((_tx_hash, receipt)) => {
                let logs = receipt
                    .get("logs")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                if let Some(ev) = decode_order_create_logs(&logs) {
                    if !ev.succeeded {
                        let status = if ev.code == 14203 {
                            OrderStatus::WouldCross
                        } else {
                            OrderStatus::Rejected
                        };
                        return SubmitOutcome {
                            status,
                            order_id: None,
                            client_order_id: clean_cloid,
                            filled_qty: 0.0,
                            avg_px: None,
                            rate_limited: matches!(ev.code, 10800..=10802),
                            err: Some(format!("PopDEX OrderCreate code={}", ev.code)),
                            rtt_us: now_us() - t0,
                        };
                    }
                    return SubmitOutcome {
                        status: OrderStatus::Open,
                        order_id: Some(ev.order_id.to_string()),
                        client_order_id: clean_cloid,
                        filled_qty: 0.0,
                        avg_px: None,
                        rate_limited: false,
                        err: None,
                        rtt_us: now_us() - t0,
                    };
                }
                SubmitOutcome {
                    status: OrderStatus::Unknown,
                    order_id: None,
                    client_order_id: clean_cloid,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: false,
                    err: Some("no OrderCreate event in receipt".into()),
                    rtt_us: now_us() - t0,
                }
            }
            Err(e) => {
                let es = e.to_string();
                SubmitOutcome {
                    status: OrderStatus::Rejected,
                    order_id: None,
                    client_order_id: clean_cloid,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: es.contains("RATE_LIMIT") || es.contains("429") || es.contains("quota"),
                    err: Some(es),
                    rtt_us: now_us() - t0,
                }
            }
        }
    }

    async fn modify_maker(&self, req: ModifyOrderReq) -> SubmitOutcome {
        // PopDEX has no native amend; cancel then place fresh ALO order.
        if let Err(e) = self
            .cancel_order(&req.symbol, &req.order_id, &req.old_client_order_id)
            .await
        {
            if e.contains("13200") {
                return SubmitOutcome {
                    status: OrderStatus::Filled,
                    order_id: Some(req.order_id),
                    client_order_id: req.new_client_order_id,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: false,
                    err: Some(e),
                    rtt_us: 0,
                };
            }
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

    async fn cancel_order(
        &self,
        _symbol: &str,
        order_id: &str,
        client_order_id: &str,
    ) -> Result<(), String> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| "PopDEX signer not configured".to_string())?;
        let oid_u128: u128 = order_id.trim().parse().unwrap_or(0);
        let clean_cloid = sanitize_client_order_id(client_order_id);
        let cloid_b32 = if oid_u128 == 0 && !clean_cloid.is_empty() {
            encode_bytes32_ascii(&clean_cloid).unwrap_or([0u8; 32])
        } else {
            [0u8; 32]
        };
        if oid_u128 == 0 && cloid_b32 == [0u8; 32] {
            return Err("cancel_order requires order_id or client_order_id".into());
        }
        let data = encode_cancel_order(&signer.main_address, oid_u128, &cloid_b32);
        let (_tx, receipt) = self
            .send_precompile_tx(&ORDER_CONTRACT, &data)
            .await
            .map_err(|e| e.to_string())?;
        let logs = receipt
            .get("logs")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if let Some(ev) = decode_order_cancel_logs(&logs) {
            if !ev.succeeded {
                // 13100 = order not found, 13201 = already cancelled -> treat as idempotent OK
                if matches!(ev.code, 13100 | 13201) {
                    return Ok(());
                }
                return Err(format!("PopDEX OrderCancel code={}", ev.code));
            }
        }
        Ok(())
    }

    async fn cancel_all(&self, symbol: Option<&str>) -> Result<(), String> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| "PopDEX signer not configured".to_string())?;
        let symbol_id = match symbol {
            Some(s) => {
                let cu = s.trim().to_uppercase();
                self.sym_meta
                    .read()
                    .get(&cu)
                    .map(|m| m.symbol_id)
                    .ok_or_else(|| format!("unknown PopDEX symbol {cu}"))?
            }
            None => 0u16,
        };
        let data = encode_cancel_all_orders(&signer.main_address, symbol_id, Some(CAT_FUTURES));
        let _ = self
            .send_precompile_tx(&ORDER_CONTRACT, &data)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn send_taker_ioc(&self, req: TakerOrderReq) -> TakerOutcome {
        let send_ts = now_us();
        let clean_cloid = sanitize_client_order_id(&req.client_order_id);
        let Some(signer) = self.signer.as_ref() else {
            return TakerOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                margin_rejected: false,
                unresolved: false,
                err: Some("PopDEX signer not configured".into()),
                send_ts_us: send_ts,
                ack_ts_us: now_us(),
                fill_ts_us: now_us(),
            };
        };
        let cu = req.symbol.trim().to_uppercase();
        let Some(meta) = self.sym_meta.read().get(&cu).cloned() else {
            return TakerOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                margin_rejected: false,
                unresolved: false,
                err: Some(format!("unknown PopDEX symbol {cu}")),
                send_ts_us: send_ts,
                ack_ts_us: now_us(),
                fill_ts_us: now_us(),
            };
        };

        // Taker Buy rounds UP to cross ask; Taker Sell rounds DOWN to cross bid.
        let round_up = req.side == Side::Buy;
        let Ok((price_18, snapped_px)) = snap_to_step_fixed18(req.limit_px, meta.tick_18, round_up)
        else {
            return TakerOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                margin_rejected: false,
                unresolved: false,
                err: Some(format!("invalid limit_px {}", req.limit_px)),
                send_ts_us: send_ts,
                ack_ts_us: now_us(),
                fill_ts_us: now_us(),
            };
        };
        let Ok((qty_18, snapped_qty)) = snap_to_step_fixed18(req.qty, meta.lot_18, false) else {
            return TakerOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                margin_rejected: false,
                unresolved: false,
                err: Some(format!("invalid qty {}", req.qty)),
                send_ts_us: send_ts,
                ack_ts_us: now_us(),
                fill_ts_us: now_us(),
            };
        };
        if price_18 == 0 || qty_18 == 0 {
            return TakerOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                margin_rejected: false,
                unresolved: false,
                err: Some("rounded price or qty is zero".into()),
                send_ts_us: send_ts,
                ack_ts_us: now_us(),
                fill_ts_us: now_us(),
            };
        }
        let cloid_b32 = encode_bytes32_ascii(&clean_cloid).unwrap_or([0u8; 32]);
        let side_b = if req.side == Side::Buy { SIDE_BUY } else { SIDE_SELL };
        let params = pack_order_params(ORDER_TYPE_LIMIT, side_b, TIF_IOC, req.reduce_only);
        let data = encode_place_order(
            &signer.main_address,
            &cloid_b32,
            meta.symbol_id,
            &params,
            price_18,
            qty_18,
            0,
            &ZERO_ADDRESS,
            0,
        );

        // Register WS terminal waiter BEFORE sending tx so instant fills aren't missed
        let (wait_tx, wait_rx) = oneshot::channel();
        if !clean_cloid.is_empty() {
            self.taker_waiters
                .lock()
                .insert(clean_cloid.clone(), wait_tx);
        }

        let tx_res = self.send_precompile_tx(&ORDER_CONTRACT, &data).await;
        let ack_ts = now_us();

        match tx_res {
            Ok((_tx_hash, receipt)) => {
                let logs = receipt
                    .get("logs")
                    .and_then(|v| v.as_array())
                    .cloned()
                    .unwrap_or_default();
                let Some(ev) = decode_order_create_logs(&logs) else {
                    self.taker_waiters.lock().remove(&clean_cloid);
                    return TakerOutcome {
                        status: OrderStatus::Unknown,
                        order_id: None,
                        filled_qty: 0.0,
                        avg_px: None,
                        rate_limited: false,
                        margin_rejected: false,
                        unresolved: true,
                        err: Some("no OrderCreate event in receipt".into()),
                        send_ts_us: send_ts,
                        ack_ts_us: ack_ts,
                        fill_ts_us: now_us(),
                    };
                };

                if !ev.succeeded {
                    self.taker_waiters.lock().remove(&clean_cloid);
                    // 14201 = IOC unfilled -> clean Canceled with 0 filled
                    let status = if ev.code == 14201 {
                        OrderStatus::Canceled
                    } else {
                        OrderStatus::Rejected
                    };
                    return TakerOutcome {
                        status,
                        order_id: None,
                        filled_qty: 0.0,
                        avg_px: None,
                        rate_limited: matches!(ev.code, 10800..=10802),
                        margin_rejected: matches!(ev.code, 12300 | 12301),
                        unresolved: false,
                        err: Some(format!("PopDEX IOC code={}", ev.code)),
                        send_ts_us: send_ts,
                        ack_ts_us: ack_ts,
                        fill_ts_us: now_us(),
                    };
                }

                let oid_str = ev.order_id.to_string();
                // Wait briefly for WS OrderUpdate (gives exact filledQty & avgDealPrice with zero REST weight)
                if let Ok(Ok(upd)) = tokio::time::timeout(Duration::from_millis(600), wait_rx).await
                {
                    let st = if upd.filled_qty >= snapped_qty * 0.9999 {
                        OrderStatus::Filled
                    } else if upd.filled_qty > 0.0 {
                        OrderStatus::PartiallyFilled
                    } else {
                        OrderStatus::Canceled
                    };
                    return TakerOutcome {
                        status: st,
                        order_id: Some(oid_str),
                        filled_qty: upd.filled_qty,
                        avg_px: upd.avg_px.or(Some(snapped_px)),
                        rate_limited: false,
                        margin_rejected: false,
                        unresolved: false,
                        err: None,
                        send_ts_us: send_ts,
                        ack_ts_us: ack_ts,
                        fill_ts_us: now_us(),
                    };
                }
                self.taker_waiters.lock().remove(&clean_cloid);

                // REST lookup for exact fill qty & VWAP
                if let Some((filled_qty, avg_px, st)) = self.fetch_order_fill_summary(&oid_str).await
                {
                    let final_st = if filled_qty >= snapped_qty * 0.9999 {
                        OrderStatus::Filled
                    } else if filled_qty > 0.0 {
                        OrderStatus::PartiallyFilled
                    } else if st == OrderStatus::Open {
                        // Should not stay open for IOC, treat as unresolved
                        OrderStatus::Unknown
                    } else {
                        OrderStatus::Canceled
                    };
                    return TakerOutcome {
                        status: final_st,
                        order_id: Some(oid_str),
                        filled_qty,
                        avg_px: avg_px.or(Some(snapped_px)),
                        rate_limited: false,
                        margin_rejected: false,
                        unresolved: final_st == OrderStatus::Unknown,
                        err: None,
                        send_ts_us: send_ts,
                        ack_ts_us: ack_ts,
                        fill_ts_us: now_us(),
                    };
                }

                // Fallback to on-chain OrderCreate status enum (5 = FullyFilled, 6 = Cancelled)
                match ev.status {
                    5 => TakerOutcome {
                        status: OrderStatus::Filled,
                        order_id: Some(oid_str),
                        filled_qty: snapped_qty,
                        avg_px: Some(snapped_px),
                        rate_limited: false,
                        margin_rejected: false,
                        unresolved: false,
                        err: None,
                        send_ts_us: send_ts,
                        ack_ts_us: ack_ts,
                        fill_ts_us: now_us(),
                    },
                    6 => TakerOutcome {
                        status: OrderStatus::Canceled,
                        order_id: Some(oid_str),
                        filled_qty: 0.0,
                        avg_px: None,
                        rate_limited: false,
                        margin_rejected: false,
                        unresolved: false,
                        err: None,
                        send_ts_us: send_ts,
                        ack_ts_us: ack_ts,
                        fill_ts_us: now_us(),
                    },
                    _ => TakerOutcome {
                        status: OrderStatus::Unknown,
                        order_id: Some(oid_str),
                        filled_qty: 0.0,
                        avg_px: None,
                        rate_limited: false,
                        margin_rejected: false,
                        unresolved: true,
                        err: Some(format!("PopDEX IOC status={} unresolved", ev.status)),
                        send_ts_us: send_ts,
                        ack_ts_us: ack_ts,
                        fill_ts_us: now_us(),
                    },
                }
            }
            Err(e) => {
                self.taker_waiters.lock().remove(&clean_cloid);
                let es = e.to_string();
                let unresolved = es.contains("TIMEOUT");
                TakerOutcome {
                    status: if unresolved {
                        OrderStatus::Unknown
                    } else {
                        OrderStatus::Rejected
                    },
                    order_id: None,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: es.contains("RATE_LIMIT") || es.contains("429") || es.contains("quota"),
                    margin_rejected: es.contains("12300")
                        || es.contains("12301")
                        || es.to_lowercase().contains("insufficient"),
                    unresolved,
                    err: Some(es),
                    send_ts_us: send_ts,
                    ack_ts_us: ack_ts,
                    fill_ts_us: now_us(),
                }
            }
        }
    }

    async fn fetch_account_snapshot(&self) -> Result<AccountSnapshot> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("PopDEX signer not configured"))?;
        let wallet = signer.main_address_hex();

        let ov_url = format!("{POPDEX_REST_URL}/api/v1/account/{wallet}/overview");
        let ov_resp = self.http.get(&ov_url).send().await?;
        if !ov_resp.status().is_success() {
            return Err(anyhow!("PopDEX overview HTTP {}", ov_resp.status()));
        }
        let ov_body: Value = ov_resp.json().await?;

        let pos_url = format!("{POPDEX_REST_URL}/api/v1/account/{wallet}/positions");
        let pos_resp = self.http.get(&pos_url).send().await?;
        if !pos_resp.status().is_success() {
            return Err(anyhow!("PopDEX positions HTTP {}", pos_resp.status()));
        }
        let pos_body: Value = pos_resp.json().await?;

        let v2c = self.venue_to_canon.read();
        parse_popdex_account_snapshot(&ov_body, &pos_body, &v2c)
    }

    async fn audit_orphan_orders(&self, tracked_order_ids: &HashSet<String>) -> usize {
        let Some(signer) = self.signer.as_ref() else {
            return 0;
        };
        let wallet = signer.main_address_hex();
        let url = format!("{POPDEX_REST_URL}/api/v1/account/{wallet}/orders");
        let Ok(resp) = self
            .http
            .get(&url)
            .query(&[("category", "Futures")])
            .send()
            .await
        else {
            return 0;
        };
        let Ok(body) = resp.json::<Value>().await else {
            return 0;
        };
        let Some(rows) = body.get("data").and_then(|d| d.as_array()) else {
            return 0;
        };
        let mut cancelled = 0usize;
        for row in rows {
            let oid = row
                .get("orderId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let cloid = row
                .get("clientOid")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            if oid.is_empty() || tracked_order_ids.contains(oid) {
                continue;
            }
            // Shared-account protection: NEVER touch perp-vol-rs orders ("vol..." prefix) or manual UI orders!
            let cloid_lower = cloid.to_lowercase();
            let is_arb_owned = cloid_lower.starts_with("arb")
                || cloid_lower.starts_with("carry")
                || cloid_lower.starts_with("pd-arb")
                || cloid_lower.starts_with("pd_arb");
            if !is_arb_owned {
                continue;
            }
            let sym = row
                .get("symbol")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if self.cancel_order(sym, oid, cloid).await.is_ok() {
                warn!("[popdex] cancelled orphan arb order oid={oid} cloid={cloid} sym={sym}");
                cancelled += 1;
            }
        }
        cancelled
    }
}

/// Authorize (or rotate via `replaceAgent`) a PopDEX Agent Key on-chain using the main wallet key (EIP-712 `0x7f`).
/// Enforces PopDEX's 10-slot limit and verifies the agent appears in `/api/v1/account/{main}/agents`.
pub async fn approve_agent_on_chain(
    main_private_key_hex: &str,
    agent_address_hex: &str,
    agent_name: &str,
    chain_id: u64,
) -> Result<String> {
    let main_signer = PopDexSigner::from_hex(main_private_key_hex, None, chain_id, NonceParity::Any)?;
    let main_addr_hex = main_signer.main_address_hex();
    let agent_addr = parse_eth_address(agent_address_hex)?;
    let agent_hex_lower = crate::popdex::signer::format_eth_address(&agent_addr);
    let name_b32 = encode_bytes32_ascii(agent_name)?;

    let http = build_popdex_http_client(15)?;
    let agents_url = format!("{POPDEX_REST_URL}/api/v1/account/{main_addr_hex}/agents");
    let resp = http.get(&agents_url).send().await?;
    if !resp.status().is_success() {
        return Err(anyhow!(
            "GET {agents_url} failed HTTP {} (has this wallet completed its first USDT deposit?)",
            resp.status()
        ));
    }
    let body: Value = resp.json().await?;
    let agents = body
        .get("data")
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default();

    info!(
        "[popdex-agent] main={} has {}/10 existing agents",
        main_addr_hex,
        agents.len()
    );

    let mut existing_same_name: Option<([u8; 20], bool)> = None;
    for row in &agents {
        let row_name = row.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let row_addr = row.get("agent").and_then(|v| v.as_str()).unwrap_or("");
        let is_expired = row
            .get("isExpired")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if row_name == agent_name {
            if let Ok(parsed) = parse_eth_address(row_addr) {
                if parsed == agent_addr && !is_expired {
                    info!(
                        "[popdex-agent] agent '{}' ({}) is already active — no tx needed",
                        agent_name, agent_hex_lower
                    );
                    return Ok("already_active".into());
                }
                existing_same_name = Some((parsed, is_expired));
            }
        }
    }

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    // expiresAt = 0 means never expire on PopDEX (or user can revoke anytime)
    let expires_at_ms = 0u64;

    let calldata = if let Some((old_agent, _)) = existing_same_name {
        info!(
            "[popdex-agent] rotating existing '{}' agent {} -> {}",
            agent_name,
            crate::popdex::signer::format_eth_address(&old_agent),
            agent_hex_lower
        );
        encode_replace_agent(&old_agent, &agent_addr, expires_at_ms, now_ms)
    } else {
        if agents.len() >= 10 {
            return Err(anyhow!(
                "PopDEX 10-agent slot limit reached for {main_addr_hex}; revoke an unused agent first"
            ));
        }
        info!(
            "[popdex-agent] approving new '{}' agent {} for main {}",
            agent_name, agent_hex_lower, main_addr_hex
        );
        encode_approve_agent(
            &agent_addr,
            &main_signer.main_address,
            &name_b32,
            expires_at_ms,
            now_ms,
            false,
        )
    };

    // Fetch strictly increasing main-wallet nonce via eth_getTransactionCount(main, "pending")
    let nonce_resp: Value = http
        .post(POPDEX_RPC_URL)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": "1",
            "method": "eth_getTransactionCount",
            "params": [main_addr_hex, "pending"]
        }))
        .send()
        .await?
        .json()
        .await?;
    let nonce_hex = nonce_resp
        .get("result")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("failed reading main wallet nonce: {nonce_resp}"))?;
    let nonce = u64::from_str_radix(nonce_hex.trim_start_matches("0x"), 16)
        .map_err(|e| anyhow!("invalid nonce hex '{nonce_hex}': {e}"))?;

    // Official PopDEX EIP-712 (0x7f) transaction signed by main wallet
    let (raw, _local_hash) =
        main_signer.sign_eip712_tx(chain_id, nonce, &ACCOUNT_CONTRACT, &calldata)?;
    let raw_hex = format!("0x{}", hex::encode(&raw));
    let send_resp: Value = http
        .post(POPDEX_RPC_URL)
        .json(&json!({
            "jsonrpc": "2.0",
            "id": "2",
            "method": "eth_sendRawTransaction",
            "params": [raw_hex]
        }))
        .send()
        .await?
        .json()
        .await?;
    if let Some(err) = send_resp.get("error") {
        return Err(anyhow!("eth_sendRawTransaction rejected: {err}"));
    }
    let tx_hash = send_resp
        .get("result")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("missing txHash in send response: {send_resp}"))?
        .to_string();

    // Wait for receipt
    let mut receipt = Value::Null;
    for _ in 0..30 {
        let r: Value = http
            .post(POPDEX_RPC_URL)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": "3",
                "method": "eth_getTransactionReceipt",
                "params": [tx_hash]
            }))
            .send()
            .await?
            .json()
            .await?;
        if let Some(res) = r.get("result").filter(|v| v.is_object()) {
            receipt = res.clone();
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if !receipt.is_object() {
        return Err(anyhow!("no receipt received yet for tx {tx_hash}"));
    }
    let ok = receipt
        .get("status")
        .and_then(|v| v.as_str())
        .map(|s| s.eq_ignore_ascii_case("0x1"))
        .unwrap_or(false);
    if !ok {
        let fail: Value = http
            .post(POPDEX_RPC_URL)
            .json(&json!({
                "jsonrpc": "2.0",
                "id": "4",
                "method": "core_getTransactionFailure",
                "params": [tx_hash]
            }))
            .send()
            .await?
            .json()
            .await?;
        return Err(anyhow!(
            "approveAgent tx reverted (tx={tx_hash}): {}",
            fail.get("result").unwrap_or(&fail)
        ));
    }

    info!(
        "[popdex-agent] SUCCESS! tx={tx_hash} main={main_addr_hex} agent={agent_hex_lower} name={agent_name}"
    );
    Ok(tx_hash)
}

fn parse_popdex_account_snapshot(
    ov_body: &Value,
    pos_body: &Value,
    venue_to_canon: &HashMap<String, String>,
) -> Result<AccountSnapshot> {
    let ov_code = ov_body.get("code").and_then(|c| c.as_str()).unwrap_or("");
    if ov_code != "200" {
        let msg = ov_body
            .get("msg")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown");
        return Err(anyhow!("PopDEX overview error {ov_code}: {msg}"));
    }
    let ov = ov_body
        .get("data")
        .filter(|d| d.is_object())
        .ok_or_else(|| anyhow!("PopDEX overview missing data object"))?;
    let equity_usd = parse_f64_val(ov.get("accountEquity"));
    let free_margin_usd = parse_f64_val(ov.get("availableMargin"));
    let used_margin_usd = parse_f64_val(ov.get("initialMargin"));

    let pos_code = pos_body.get("code").and_then(|c| c.as_str()).unwrap_or("");
    if pos_code != "200" {
        let msg = pos_body
            .get("msg")
            .and_then(|m| m.as_str())
            .unwrap_or("unknown");
        return Err(anyhow!("PopDEX positions error {pos_code}: {msg}"));
    }
    let pos_rows = pos_body
        .get("data")
        .and_then(|d| d.as_array())
        .ok_or_else(|| anyhow!("PopDEX positions missing data array"))?;

    let mut positions = Vec::new();
    for row in pos_rows {
        let hold = parse_f64_val(row.get("holdQty"));
        if hold.abs() <= 1e-12 {
            continue;
        }
        let side_str = row
            .get("positionSide")
            .and_then(|s| s.as_str())
            .unwrap_or("Long");
        let signed_qty = if side_str.eq_ignore_ascii_case("Short") {
            -hold.abs()
        } else {
            hold.abs()
        };
        let venue_sym = row
            .get("symbol")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .trim()
            .to_uppercase();
        let canon = venue_to_canon
            .get(&venue_sym)
            .cloned()
            .unwrap_or_else(|| {
                venue_sym
                    .trim_end_matches("USDT")
                    .trim_end_matches("USDC")
                    .to_string()
            });
        let liq_raw = parse_f64_val(row.get("liquidationPrice"));
        let entry_raw = parse_f64_val(row.get("avgOpenPrice"));
        let upnl_raw = parse_f64_val(row.get("unPnl"));
        positions.push(VenuePosition {
            symbol: canon,
            size: signed_qty,
            entry_px: if entry_raw > 0.0 { Some(entry_raw) } else { None },
            unrealized_pnl: Some(upnl_raw),
            liq_px: if liq_raw > 0.0 { Some(liq_raw) } else { None },
        });
    }

    // Cross-endpoint consistency guard: resting limit orders never create maintenance margin
    // (`mmr`) or unrealized PnL (`balances[].upl`), so an empty positions list when overview
    // reports active `mmr` or non-zero `upl` indicates an upstream stale/glitchy response.
    let mmr = parse_f64_val(ov.get("mmr"));
    let total_abs_upl: f64 = ov
        .get("balances")
        .and_then(|b| b.as_array())
        .map(|arr| {
            arr.iter()
                .map(|row| parse_f64_val(row.get("upl")).abs())
                .filter(|v| v.is_finite())
                .sum()
        })
        .unwrap_or(0.0);
    if positions.is_empty() && (mmr > 1e-6 || total_abs_upl > 0.01) {
        return Err(anyhow!(
            "PopDEX inconsistent snapshot: empty positions while overview reports mmr={mmr:.6}, abs_upl=${total_abs_upl:.4}"
        ));
    }

    Ok(AccountSnapshot {
        venue: Some(VenueId::PopDex),
        equity_usd,
        free_collateral_usd: free_margin_usd,
        margin_used_usd: used_margin_usd,
        positions,
        ts_us: now_us(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_overview(mmr: &str, upl: &str, initial_margin: &str) -> Value {
        json!({
            "code": "200",
            "msg": "success",
            "data": {
                "accountEquity": "758.65",
                "availableMargin": "620.00",
                "initialMargin": initial_margin,
                "mmr": mmr,
                "balances": [{
                    "token": "USDT",
                    "upl": upl
                }]
            }
        })
    }

    #[test]
    fn popdex_snapshot_rejects_positions_error_code_and_missing_data() {
        let ov = sample_overview("0.09", "32.15", "138.65");
        let v2c = HashMap::new();

        let pos_err = json!({
            "code": "500",
            "msg": "internal error",
            "data": null
        });
        let err = parse_popdex_account_snapshot(&ov, &pos_err, &v2c).unwrap_err();
        assert!(err.to_string().contains("PopDEX positions error 500"));

        let pos_null = json!({
            "code": "200",
            "msg": "success",
            "data": null
        });
        let err = parse_popdex_account_snapshot(&ov, &pos_null, &v2c).unwrap_err();
        assert!(err.to_string().contains("missing data array"));

        let ov_null = json!({
            "code": "200",
            "msg": "success",
            "data": null
        });
        let pos_empty = json!({"code": "200", "msg": "success", "data": []});
        let err = parse_popdex_account_snapshot(&ov_null, &pos_empty, &v2c).unwrap_err();
        assert!(err.to_string().contains("overview missing data object"));
    }

    #[test]
    fn popdex_snapshot_rejects_empty_positions_when_overview_shows_open_risk() {
        let v2c = HashMap::new();
        let pos_empty = json!({"code": "200", "msg": "success", "data": []});

        // Overview shows active mmr/upl while positions returned [] -> must fail!
        let ov_active = sample_overview("0.096385", "32.14", "129.60");
        let err = parse_popdex_account_snapshot(&ov_active, &pos_empty, &v2c).unwrap_err();
        assert!(err.to_string().contains("inconsistent snapshot"));

        // Account with resting limit orders only (initialMargin > 0, mmr = 0, upl = 0) -> valid empty positions!
        let ov_orders_only = sample_overview("0", "0", "50.0");
        let snap = parse_popdex_account_snapshot(&ov_orders_only, &pos_empty, &v2c).unwrap();
        assert!(snap.positions.is_empty());
        assert!((snap.equity_usd - 758.65).abs() < 1e-6);
    }

    #[test]
    fn popdex_snapshot_parses_valid_positions() {
        let ov = sample_overview("0.096385", "32.14", "129.60");
        let pos = json!({
            "code": "200",
            "msg": "success",
            "data": [{
                "symbol": "CRWVUSDT",
                "holdQty": "7.62",
                "positionSide": "Short",
                "avgOpenPrice": "59.17",
                "unPnl": "20.25",
                "liquidationPrice": "120.5"
            }]
        });
        let snap = parse_popdex_account_snapshot(&ov, &pos, &HashMap::new()).unwrap();
        assert_eq!(snap.positions.len(), 1);
        assert_eq!(snap.positions[0].symbol, "CRWV");
        assert!((snap.positions[0].size - (-7.62)).abs() < 1e-9);
    }
}
