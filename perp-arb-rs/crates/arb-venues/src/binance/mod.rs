use crate::traits::{
    ExchangeAdapter, MakerOrderReq, MarketEvent, ModifyOrderReq, SharedBooks, SharedSpecs,
    SubmitOutcome, TakerOrderReq, TakerOutcome,
};
use anyhow::{anyhow, Result};
use arb_core::{
    now_us, AccountSnapshot, InstrumentSpec, OrderBook, OrderStatus, VenueId,
};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use parking_lot::{Mutex, RwLock};
use reqwest::Client;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};

pub const BINANCE_F_REST_URL: &str = "https://fapi.binance.com";
pub const BINANCE_F_WS_URL: &str = "wss://fstream.binance.com/ws";

/// Ultra-low-latency read-only Binance USD-M Futures `bookTicker` Leader feed (~5.6ms in Tokyo).
/// Supplies primary crypto price discovery 100-750ms ahead of Hyperliquid & PopDEX.
pub struct BinanceFuturesLeader {
    http: Client,
    books: SharedBooks,
    specs: SharedSpecs,
    /// e.g. "BTCUSDT" -> "BTC"
    pair_to_sym: RwLock<HashMap<String, String>>,
    /// e.g. "BTC" -> "BTCUSDT"
    sym_to_pair: RwLock<HashMap<String, String>>,
    /// Coalesce sub-tick L1 size flicker: (bid_px, ask_px, micro, recv_ts_us).
    /// Only updates `self.books` immediately on price tick change or >=50ms elapsed (~90% less write-lock traffic!).
    last_emit: Mutex<HashMap<String, (f64, f64, f64, i64)>>,
    ws_ready: AtomicBool,
}

impl BinanceFuturesLeader {
    pub fn new(books: SharedBooks, specs: SharedSpecs) -> Self {
        let http = Client::builder()
            .pool_idle_timeout(Duration::from_secs(60))
            .tcp_nodelay(true)
            .timeout(Duration::from_secs(10))
            .build()
            .expect("reqwest client");
        Self {
            http,
            books,
            specs,
            pair_to_sym: RwLock::new(HashMap::new()),
            sym_to_pair: RwLock::new(HashMap::new()),
            last_emit: Mutex::new(HashMap::new()),
            ws_ready: AtomicBool::new(false),
        }
    }

    /// Discover active USD-M perpetual contracts on Binance Futures (fallback to `<SYM>USDT` if REST fails).
    pub async fn load_markets(&self, symbols: &[(String, Option<String>)]) -> Result<Vec<String>> {
        if symbols.is_empty() {
            return Ok(vec![]);
        }
        let mut active_pairs: HashMap<String, (u32, u32)> = HashMap::new();
        match self
            .http
            .get(format!("{BINANCE_F_REST_URL}/fapi/v1/exchangeInfo"))
            .send()
            .await
        {
            Ok(resp) => {
                if let Ok(body) = resp.json::<Value>().await {
                    if let Some(arr) = body.get("symbols").and_then(|v| v.as_array()) {
                        for s in arr {
                            let status = s.get("status").and_then(|v| v.as_str()).unwrap_or("");
                            let ctype =
                                s.get("contractType").and_then(|v| v.as_str()).unwrap_or("");
                            if status == "TRADING" && ctype == "PERPETUAL" {
                                if let Some(pair) = s.get("symbol").and_then(|v| v.as_str()) {
                                    let pdec = s
                                        .get("pricePrecision")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(4)
                                        as u32;
                                    let qdec = s
                                        .get("quantityPrecision")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(3)
                                        as u32;
                                    active_pairs.insert(pair.to_uppercase(), (pdec, qdec));
                                }
                            }
                        }
                    }
                }
            }
            Err(e) => {
                warn!(
                    "[binance-f] exchangeInfo fetch warning ({}) — falling back to <SYM>USDT",
                    e
                );
            }
        }

        let mut loaded = Vec::new();
        for (sym, ov) in symbols {
            let sym_up = sym.to_uppercase();
            let candidate = ov
                .clone()
                .unwrap_or_else(|| format!("{sym_up}USDT"))
                .to_uppercase();
            let pair = if active_pairs.is_empty() || active_pairs.contains_key(&candidate) {
                candidate
            } else {
                // Support 1000-unit Binance perpetual aliases (e.g. kPEPE -> 1000PEPEUSDT, PEPE -> 1000PEPEUSDT)
                let stripped = sym_up
                    .strip_prefix('K')
                    .or_else(|| sym_up.strip_prefix("1000"))
                    .unwrap_or(&sym_up);
                let alt_1000 = format!("1000{stripped}USDT");
                let alt_plain = format!("{stripped}USDT");
                if active_pairs.contains_key(&alt_1000) {
                    alt_1000
                } else if active_pairs.contains_key(&alt_plain) {
                    alt_plain
                } else {
                    continue;
                }
            };
            let (pdec, qdec) = active_pairs.get(&pair).copied().unwrap_or((4, 3));
            let spec = InstrumentSpec {
                venue: VenueId::BinanceF,
                symbol: sym.clone(),
                venue_symbol: pair.clone(),
                market_id: 0,
                price_decimals: pdec,
                size_decimals: qdec,
                tick_size: 10f64.powi(-(pdec as i32)),
                step_size: 10f64.powi(-(qdec as i32)),
                min_base: 10f64.powi(-(qdec as i32)),
                min_notional: 5.0,
                maker_fee_bps: 2.0,
                taker_fee_bps: 5.0,
                max_leverage: 20.0,
                use_hl_sigfig: false,
                tick_tiers: Vec::new(),
            };
            self.specs
                .write()
                .insert((VenueId::BinanceF, sym.clone()), spec);
            self.books
                .write()
                .entry((VenueId::BinanceF, sym.clone()))
                .or_insert_with(OrderBook::new);
            self.pair_to_sym.write().insert(pair.clone(), sym.clone());
            self.sym_to_pair.write().insert(sym.clone(), pair.clone());
            loaded.push(sym.clone());
        }
        info!(
            "[binance-f] loaded {}/{} crypto leader bookTicker feeds",
            loaded.len(),
            symbols.len()
        );
        Ok(loaded)
    }

    /// Spawn read-only combined `bookTicker` WebSocket stream for all loaded crypto leaders.
    pub fn spawn_ws(
        self: &Arc<Self>,
        market_tx: mpsc::UnboundedSender<MarketEvent>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut backoff_ms = 500u64;
            while !*shutdown.borrow() {
                let streams: Vec<String> = this
                    .sym_to_pair
                    .read()
                    .values()
                    .map(|p| format!("{}@bookTicker", p.to_lowercase()))
                    .collect();
                if streams.is_empty() {
                    return;
                }
                match tokio_tungstenite::connect_async(BINANCE_F_WS_URL).await {
                    Ok((ws_stream, _)) => {
                        backoff_ms = 500;
                        let (mut sink, mut read) = ws_stream.split();
                        // Subscribe via JSON frames in chunks of 40 (avoids URL length limits for 80-200 streams)
                        let mut sub_ok = true;
                        for (idx, chunk) in streams.chunks(40).enumerate() {
                            let sub_msg = serde_json::json!({
                                "method": "SUBSCRIBE",
                                "params": chunk,
                                "id": idx + 1,
                            });
                            if let Err(e) = sink.send(Message::Text(sub_msg.to_string())).await {
                                warn!("[binance-f] WS subscribe send error: {}", e);
                                sub_ok = false;
                                break;
                            }
                            if idx > 0 {
                                tokio::time::sleep(Duration::from_millis(120)).await;
                            }
                        }
                        if !sub_ok {
                            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                            continue;
                        }
                        info!(
                            "[binance-f] WS connected ({} bookTicker streams via JSON SUBSCRIBE)",
                            streams.len()
                        );
                        this.ws_ready.store(true, Ordering::SeqCst);
                        let _ = market_tx.send(MarketEvent::StreamUp(VenueId::BinanceF));
                        let mut ping_iv = tokio::time::interval(Duration::from_secs(10));
                        ping_iv.tick().await;
                        let mut last_rx = tokio::time::Instant::now();
                        let mut ticks: u64 = 0;

                        loop {
                            tokio::select! {
                                _ = shutdown.changed() => {
                                    if *shutdown.borrow() { break; }
                                }
                                _ = ping_iv.tick() => {
                                    ticks += 1;
                                    // Guard against half-open TCP stalls (e.g. Binance 24h forced disconnect without FIN):
                                    // with 40+ active bookTicker streams, frames arrive every <100ms; >=25s silence means dead socket.
                                    if last_rx.elapsed() >= Duration::from_secs(25) {
                                        warn!("[binance-f] WS read idle timeout ({:.1}s) — reconnecting", last_rx.elapsed().as_secs_f64());
                                        break;
                                    }
                                    if ticks % 2 == 0 && sink.send(Message::Ping(vec![])).await.is_err() {
                                        break;
                                    }
                                }
                                frame = read.next() => {
                                    match frame {
                                        Some(Ok(Message::Text(txt))) => {
                                            last_rx = tokio::time::Instant::now();
                                            if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                                this.handle_ticker_msg(&v, &market_tx);
                                            }
                                        }
                                        Some(Ok(Message::Ping(p))) => {
                                            last_rx = tokio::time::Instant::now();
                                            let _ = sink.send(Message::Pong(p)).await;
                                        }
                                        Some(Ok(Message::Pong(_))) => {
                                            last_rx = tokio::time::Instant::now();
                                        }
                                        Some(Ok(Message::Close(_))) | None => break,
                                        Some(Err(e)) => {
                                            warn!("[binance-f] WS error: {}", e);
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        this.ws_ready.store(false, Ordering::SeqCst);
                        let _ = market_tx.send(MarketEvent::StreamDown(VenueId::BinanceF));
                    }
                    Err(e) => {
                        warn!(
                            "[binance-f] WS connect error: {} — retry in {}ms",
                            e, backoff_ms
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

    pub fn handle_ticker_msg(&self, v: &Value, market_tx: &mpsc::UnboundedSender<MarketEvent>) {
        let data = v.get("data").unwrap_or(v);
        let Some(pair) = data.get("s").and_then(|x| x.as_str()) else {
            return;
        };
        let Some(sym) = self.pair_to_sym.read().get(pair).cloned() else {
            return;
        };
        let bid_px = parse_f64(data.get("b"));
        let bid_sz = parse_f64(data.get("B"));
        let ask_px = parse_f64(data.get("a"));
        let ask_sz = parse_f64(data.get("A"));
        if bid_px <= 0.0 || ask_px <= 0.0 || bid_px >= ask_px {
            return;
        }
        let seq = data.get("u").and_then(|x| x.as_u64()).unwrap_or(0);
        let recv_ts = now_us();
        let micro = if bid_sz + ask_sz > 0.0 {
            (bid_px * ask_sz + ask_px * bid_sz) / (bid_sz + ask_sz)
        } else {
            0.5 * (bid_px + ask_px)
        };
        // Update shared book IMMEDIATELY on any bid/ask price change or >=50ms elapsed
        // (avoids ~90% of `books.write()` lock traffic from pure L1 queue-size flicker while keeping 0ms price latency!).
        let (should_update_book, should_emit) = {
            let mut map = self.last_emit.lock();
            match map.get(&sym).copied() {
                Some((prev_b, prev_a, prev_m, prev_t)) => {
                    let px_changed =
                        (bid_px - prev_b).abs() > 1e-12 || (ask_px - prev_a).abs() > 1e-12;
                    let micro_moved =
                        prev_m > 0.0 && ((micro / prev_m - 1.0).abs() * 1e4) >= 0.15;
                    let stale_book = recv_ts - prev_t >= 50_000;
                    let stale_emit = recv_ts - prev_t >= 25_000;
                    let upd = px_changed || stale_book;
                    let emit = px_changed || micro_moved || stale_emit;
                    if upd || emit {
                        map.insert(sym.clone(), (bid_px, ask_px, micro, recv_ts));
                    }
                    (upd, emit)
                }
                None => {
                    map.insert(sym.clone(), (bid_px, ask_px, micro, recv_ts));
                    (true, true)
                }
            }
        };
        if should_update_book {
            let mut books = self.books.write();
            if let Some(b) = books.get_mut(&(VenueId::BinanceF, sym.clone())) {
                b.apply_snapshot(vec![(bid_px, bid_sz)], vec![(ask_px, ask_sz)], seq);
            }
        }
        if should_emit {
            let _ = market_tx.send(MarketEvent::BookUpdated {
                venue: VenueId::BinanceF,
                symbol: sym,
                recv_ts_us: recv_ts,
            });
        }
    }
}

fn parse_f64(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

#[async_trait]
impl ExchangeAdapter for BinanceFuturesLeader {
    fn venue_id(&self) -> VenueId {
        VenueId::BinanceF
    }

    fn supports_maker(&self) -> bool {
        false
    }

    fn is_ready_to_trade(&self) -> bool {
        self.ws_ready.load(Ordering::Acquire)
    }

    async fn place_maker_alo(&self, req: MakerOrderReq) -> SubmitOutcome {
        SubmitOutcome {
            status: OrderStatus::Rejected,
            order_id: None,
            client_order_id: req.client_order_id,
            filled_qty: 0.0,
            avg_px: None,
            rate_limited: false,
            err: Some("binance-f is read-only leader".into()),
            rtt_us: 0,
        }
    }

    async fn modify_maker(&self, req: ModifyOrderReq) -> SubmitOutcome {
        SubmitOutcome {
            status: OrderStatus::Rejected,
            order_id: Some(req.order_id),
            client_order_id: req.new_client_order_id,
            filled_qty: 0.0,
            avg_px: None,
            rate_limited: false,
            err: Some("binance-f is read-only leader".into()),
            rtt_us: 0,
        }
    }

    async fn cancel_order(
        &self,
        _symbol: &str,
        _order_id: &str,
        _cloid: &str,
    ) -> std::result::Result<(), String> {
        Ok(())
    }

    async fn cancel_all(&self, _symbol: Option<&str>) -> std::result::Result<(), String> {
        Ok(())
    }

    async fn send_taker_ioc(&self, _req: TakerOrderReq) -> TakerOutcome {
        let now = now_us();
        TakerOutcome {
            status: OrderStatus::Rejected,
            order_id: None,
            filled_qty: 0.0,
            avg_px: None,
            rate_limited: false,
            margin_rejected: false,
            unresolved: false,
            err: Some("binance-f is read-only leader".into()),
            send_ts_us: now,
            ack_ts_us: now,
            fill_ts_us: now,
        }
    }

    async fn fetch_account_snapshot(&self) -> Result<AccountSnapshot> {
        Err(anyhow!("binance-f is read-only leader"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_binance_book_ticker_parsing() {
        let books = Arc::new(RwLock::new(HashMap::new()));
        let specs = Arc::new(RwLock::new(HashMap::new()));
        let adp = BinanceFuturesLeader::new(Arc::clone(&books), specs);
        adp.pair_to_sym
            .write()
            .insert("BTCUSDT".into(), "BTC".into());
        books
            .write()
            .insert((VenueId::BinanceF, "BTC".into()), OrderBook::new());

        let (tx, mut rx) = mpsc::unbounded_channel();
        let msg: Value = serde_json::from_str(
            r#"{
                "stream":"btcusdt@bookTicker",
                "data":{"e":"bookTicker","u":123456,"s":"BTCUSDT","b":"46672.40","B":"0.304","a":"46672.50","A":"6.125","E":1796970719661}
            }"#,
        )
        .unwrap();
        adp.handle_ticker_msg(&msg, &tx);

        match rx.try_recv().expect("must emit BookUpdated") {
            MarketEvent::BookUpdated { venue, symbol, .. } => {
                assert_eq!(venue, VenueId::BinanceF);
                assert_eq!(symbol, "BTC");
            }
            _ => panic!("expected BookUpdated"),
        }
        let bbo = books
            .read()
            .get(&(VenueId::BinanceF, "BTC".into()))
            .unwrap()
            .bbo()
            .expect("must have valid bbo");
        assert!((bbo.bid_px - 46672.40).abs() < 1e-6);
        assert!((bbo.ask_px - 46672.50).abs() < 1e-6);
        assert!(bbo.microprice > bbo.bid_px && bbo.microprice < bbo.ask_px);
    }
}
