use crate::traits::{SharedBbos, VenueEvent};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};
use vol_core::{canonical_symbol, now_ms, MarketBbo, VenueId};

pub const BINANCE_F_WS_URL: &str = "wss://fstream.binance.com/stream";

/// Read-only Binance USD-M Futures `bookTicker` Leader feed for crypto fair-price discovery
/// and 250ms toxic jump detection. Never holds keys or sends orders.
pub struct BinanceFuturesLeader {
    bbos: SharedBbos,
    /// symbol -> (last_mid, last_emit_ms) flicker filter
    last_emit: Mutex<HashMap<String, (f64, i64)>>,
    stream_ok: Arc<AtomicBool>,
}

impl BinanceFuturesLeader {
    pub fn new(bbos: SharedBbos) -> Self {
        Self {
            bbos,
            last_emit: Mutex::new(HashMap::new()),
            stream_ok: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn is_healthy(&self) -> bool {
        self.stream_ok.load(Ordering::Relaxed)
    }

    pub async fn start_stream(
        self: Arc<Self>,
        canonical_symbols: Vec<String>,
        tx: mpsc::Sender<VenueEvent>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        if canonical_symbols.is_empty() {
            return;
        }
        let mut pair_to_sym: HashMap<String, String> = HashMap::new();
        let mut streams = Vec::new();
        for s in &canonical_symbols {
            let canon = canonical_symbol(s);
            let pair = format!("{canon}USDT");
            streams.push(format!("{}@bookTicker", pair.to_ascii_lowercase()));
            pair_to_sym.insert(pair, canon);
        }
        let ws_url = format!("{BINANCE_F_WS_URL}?streams={}", streams.join("/"));
        let mut backoff = Duration::from_secs(1);

        loop {
            if *shutdown.borrow() {
                break;
            }
            match tokio_tungstenite::connect_async(&ws_url).await {
                Ok((ws, _)) => {
                    backoff = Duration::from_secs(1);
                    let (mut write, mut read) = ws.split();
                    self.stream_ok.store(true, Ordering::Relaxed);
                    let _ = tx.send(VenueEvent::StreamUp(VenueId::BinanceF)).await;
                    info!(
                        "[binance-f] read-only leader WS connected ({} symbols)",
                        streams.len()
                    );

                    let mut ping = tokio::time::interval(Duration::from_secs(30));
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
                                            self.handle_frame(&val, &pair_to_sym, &tx);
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
                            venue: VenueId::BinanceF,
                            reason: "ws_disconnected".into(),
                        })
                        .await;
                }
                Err(e) => {
                    warn!("[binance-f] WS connect error: {e}; retrying in {:?}", backoff);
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

    fn handle_frame(
        &self,
        val: &Value,
        pair_to_sym: &HashMap<String, String>,
        tx: &mpsc::Sender<VenueEvent>,
    ) {
        let d = val.get("data").unwrap_or(val);
        let Some(pair) = d.get("s").and_then(|v| v.as_str()) else {
            return;
        };
        let Some(sym) = pair_to_sym.get(&pair.to_ascii_uppercase()) else {
            return;
        };
        let bid: f64 = d
            .get("b")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.0);
        let ask: f64 = d
            .get("a")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.0);
        if !(bid > 0.0 && ask >= bid) {
            return;
        }
        let mid = 0.5 * (bid + ask);
        let ts = now_ms();

        // Coalesce sub-0.15bp noise within 25ms
        {
            let mut map = self.last_emit.lock();
            if let Some(&(prev_mid, prev_ts)) = map.get(sym) {
                let diff_bps = ((mid / prev_mid) - 1.0).abs() * 10_000.0;
                if diff_bps < 0.15 && ts - prev_ts < 25 {
                    return;
                }
            }
            map.insert(sym.clone(), (mid, ts));
        }

        let bbo = MarketBbo {
            bid,
            ask,
            bid_size: d
                .get("B")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .unwrap_or(0.0),
            ask_size: d
                .get("A")
                .and_then(|v| v.as_str())
                .and_then(|s| s.parse().ok())
                .unwrap_or(0.0),
            mark: mid,
            funding_rate_hourly: 0.0,
            ts_ms: ts,
        };
        self.bbos.write().insert((VenueId::BinanceF, sym.clone()), bbo);
        let _ = tx.try_send(VenueEvent::LeaderTick {
            symbol: sym.clone(),
            mid,
            bid,
            ask,
            ts_ms: ts,
        });
    }
}
