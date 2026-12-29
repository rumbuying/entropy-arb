pub mod signer;

use crate::traits::{
    ExchangeAdapter, FillDeduper, MakerOrderReq, MarketEvent, ModifyOrderReq, PrivateEvent,
    SharedBooks, SharedSpecs, SubmitOutcome, TakerOrderReq, TakerOutcome,
};
use anyhow::{anyhow, Result};
use arb_core::{
    now_ms, now_us, AccountSnapshot, FillEvent, FundingUpdate, InstrumentSpec, OrderBook,
    OrderStatus, OrderUpdateEvent, Side, VenueId, VenuePosition,
};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use parking_lot::{Mutex, RwLock};
use reqwest::Client;
use serde_json::{json, Value};
use signer::{
    HlBatchModifyAction, HlCancelAction, HlCancelByCloidAction, HlCancelByCloidItem, HlCancelItem,
    HlLimitTif, HlModifyWire, HlOidOrCloid, HlOrderAction, HlOrderTypeWire, HlOrderWire, HlSigner,
    HlUpdateLeverageAction,
};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

pub const HL_API_URL: &str = "https://api.hyperliquid.xyz";
pub const HL_WS_URL: &str = "wss://api.hyperliquid.xyz/ws";

pub struct HyperliquidAdapter {
    venue: VenueId,
    dex: String,
    http: Client,
    signer: Option<Arc<HlSigner>>,
    books: SharedBooks,
    specs: SharedSpecs,
    /// Map exchange coin name (e.g. "io:MU" or "SOL") -> canonical symbol ("MU" or "SOL")
    coin_to_sym: Arc<RwLock<HashMap<String, String>>>,
    /// Map canonical symbol -> exchange coin name
    sym_to_coin: Arc<RwLock<HashMap<String, String>>>,
    /// Active WS outbound channel for `post` requests (5.8ms Tokyo path)
    ws_tx: Arc<RwLock<Option<mpsc::UnboundedSender<String>>>>,
    pending_posts: Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>,
    post_seq: AtomicU64,
    ws_ready: Arc<AtomicBool>,
    private_ready: Arc<AtomicBool>,
    /// Track resting (asset_id, cloid) by symbol for fast cancel_all
    known_cloids: Arc<Mutex<HashMap<String, Vec<(u32, String)>>>>,
    /// When BOTH `hl-main` and `entropy-io` run on the same HL Unified Account,
    /// only ONE adapter (`entropy-io`) adds `(spot.total - spot.hold)` to `equity_usd`
    /// so total equity is 100% invariant with zero double-counting!
    include_spot_in_equity: bool,
    /// Opt-in public `trades` WS channel subscription (used by `hl-mm` shadow fill simulator).
    subscribe_trades: bool,
    /// Symbols marked `onlyIsolated` / `noCross` on HIP-3 (must use <= 2x isolated leverage so
    /// entry liquidation distance ~46.5% stays safely above `min_liq_distance_pct = 30%`!).
    only_iso_syms: Arc<RwLock<HashSet<String>>>,
    /// `onlyIsolated` symbols whose on-chain 2x isolated leverage has been confirmed this session.
    iso_lev_confirmed: Arc<Mutex<HashSet<String>>>,
}

#[derive(Debug, Clone)]
pub struct HlOpenOrder {
    pub symbol: String,
    pub order_id: String,
    pub cloid: String,
    pub side: Side,
    pub price: f64,
    pub qty: f64,
    pub orig_qty: f64,
    pub reduce_only: bool,
}

fn isolated_target_leverage(market_max: f64) -> u32 {
    if market_max <= 4.0 { 1 } else { 2 }
}

impl HyperliquidAdapter {
    pub fn new(
        venue: VenueId,
        dex: String,
        signer: Option<Arc<HlSigner>>,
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
            venue,
            dex,
            http,
            signer,
            books,
            specs,
            coin_to_sym: Arc::new(RwLock::new(HashMap::new())),
            sym_to_coin: Arc::new(RwLock::new(HashMap::new())),
            ws_tx: Arc::new(RwLock::new(None)),
            pending_posts: Arc::new(Mutex::new(HashMap::new())),
            post_seq: AtomicU64::new(1),
            ws_ready: Arc::new(AtomicBool::new(false)),
            private_ready: Arc::new(AtomicBool::new(false)),
            known_cloids: Arc::new(Mutex::new(HashMap::new())),
            include_spot_in_equity: true,
            subscribe_trades: false,
            only_iso_syms: Arc::new(RwLock::new(HashSet::new())),
            iso_lev_confirmed: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub fn with_spot_in_equity(mut self, include: bool) -> Self {
        self.include_spot_in_equity = include;
        self
    }

    pub fn with_public_trades(mut self, enabled: bool) -> Self {
        self.subscribe_trades = enabled;
        self
    }

    async fn post_info(&self, payload: &Value) -> Result<Value> {
        let resp = self
            .http
            .post(format!("{HL_API_URL}/info"))
            .json(payload)
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        if !status.is_success() {
            return Err(anyhow!("HL /info HTTP {}: {}", status.as_u16(), text));
        }
        Ok(serde_json::from_str(&text)?)
    }

    /// Load metadata for requested canonical symbols (`(symbol, override_coin_opt)`).
    pub async fn load_markets(&self, symbols: &[(String, Option<String>)]) -> Result<Vec<String>> {
        if symbols.is_empty() {
            return Ok(Vec::new());
        }
        let (dex_index, meta): (Option<usize>, Value) = if self.dex.is_empty() {
            (None, self.post_info(&json!({"type": "meta"})).await?)
        } else {
            let dexs = self.post_info(&json!({"type": "perpDexs"})).await?;
            let names: Vec<String> = dexs
                .as_array()
                .ok_or_else(|| anyhow!("perpDexs not array"))?
                .iter()
                .map(|d| {
                    d.as_object()
                        .and_then(|o| o.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string()
                })
                .collect();
            let idx = names
                .iter()
                .position(|n| n == &self.dex)
                .ok_or_else(|| anyhow!("HL dex '{}' not found", self.dex))?;
            let m = self
                .post_info(&json!({"type": "meta", "dex": self.dex}))
                .await?;
            (Some(idx), m)
        };

        let universe = meta
            .get("universe")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow!("HL meta missing universe"))?;

        // Check HL cumulative request quota once (read-only /info) before deciding whether to run
        // boot-time `updateLeverage` writes — never burn the 1/10s drip token when over quota!
        let allow_boot_leverage = if let Some(signer) = &self.signer {
            match self
                .post_info(&json!({"type": "userRateLimit", "user": signer.query_address}))
                .await
            {
                Ok(rl) => {
                    let used = rl.get("nRequestsUsed").and_then(|v| v.as_u64()).unwrap_or(0);
                    let cap = rl.get("nRequestsCap").and_then(|v| v.as_u64()).unwrap_or(u64::MAX);
                    if used >= cap {
                        info!(
                            "[{}] quota deficit ({} >= {}) — skipping boot updateLeverage writes",
                            self.venue, used, cap
                        );
                        false
                    } else {
                        true
                    }
                }
                Err(_) => false,
            }
        } else {
            false
        };

        let mut loaded = Vec::new();
        for (sym, ov) in symbols {
            let want_bare = ov.as_deref().unwrap_or(sym.as_str()).to_uppercase();
            let want_prefixed = if self.dex.is_empty() {
                want_bare.clone()
            } else {
                format!("{}:{}", self.dex, want_bare)
            };

            let mut found = None;
            for (idx, a) in universe.iter().enumerate() {
                if a.get("isDelisted").and_then(|v| v.as_bool()).unwrap_or(false) {
                    continue;
                }
                let name = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
                if name.eq_ignore_ascii_case(&want_prefixed)
                    || name.eq_ignore_ascii_case(&want_bare)
                {
                    let asset_id = match dex_index {
                        None => idx as i64,
                        Some(di) => 110_000 + (di as i64 - 1) * 10_000 + idx as i64,
                    };
                    let sz_dec = a.get("szDecimals").and_then(|v| v.as_u64()).unwrap_or(2) as u32;
                    let max_lev = a.get("maxLeverage").and_then(|v| v.as_f64()).unwrap_or(10.0);
                    let only_iso = a
                        .get("onlyIsolated")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                        || a.get("marginMode").and_then(|v| v.as_str()) == Some("noCross");
                    let growth_enabled = a.get("growthMode").and_then(|v| v.as_str()) == Some("enabled");
                    found = Some((name.to_string(), asset_id, sz_dec, max_lev, only_iso, growth_enabled));
                    break;
                }
            }

            if let Some((coin, asset_id, sz_dec, max_lev, only_iso, growth_enabled)) = found {
                let min_base = 10f64.powi(-(sz_dec as i32));
                let (maker_fee, taker_fee) = if self.dex.is_empty() {
                    (1.5, 4.5)
                } else if growth_enabled {
                    // Verified from live HIP-3 Growth Mode fills (`io:*` and `xyz:*`): 0.30bp maker / 0.90bp taker
                    (0.30, 0.90)
                } else {
                    // Standard non-growth HIP-3 fee schedule (2x base = 3.0bp maker / 9.0bp taker)
                    (3.0, 9.0)
                };
                let spec = InstrumentSpec {
                    venue: self.venue,
                    symbol: sym.clone(),
                    venue_symbol: coin.clone(),
                    market_id: asset_id,
                    price_decimals: 6u32.saturating_sub(sz_dec),
                    size_decimals: sz_dec,
                    tick_size: 0.0,
                    step_size: min_base,
                    min_base,
                    min_notional: 10.0,
                    maker_fee_bps: maker_fee,
                    taker_fee_bps: taker_fee,
                    max_leverage: max_lev,
                    use_hl_sigfig: true,
                    tick_tiers: Vec::new(),
                };
                self.specs.write().insert((self.venue, sym.clone()), spec);
                self.books
                    .write()
                    .entry((self.venue, sym.clone()))
                    .or_insert_with(OrderBook::new);
                self.coin_to_sym.write().insert(coin.clone(), sym.clone());
                self.sym_to_coin.write().insert(sym.clone(), coin.clone());
                // Enforce safe 2x isolated leverage on boot ONLY for `onlyIsolated` HIP-3 assets
                // (`3x` isolated yields 29.8% liq distance, immediately breaching `min_liq_distance_pct = 30%`!
                // `2x` isolated yields ~46.5% liq distance — safely +16.5% above the 30% guard!).
                if only_iso {
                    self.only_iso_syms.write().insert(sym.clone());
                }
                if allow_boot_leverage && only_iso {
                    let target_lev = isolated_target_leverage(max_lev);
                    let act = HlUpdateLeverageAction {
                        kind: "updateLeverage",
                        asset: asset_id as u32,
                        is_cross: false,
                        leverage: target_lev,
                    };
                    match self.send_action(act).await {
                        Ok((body, _)) => {
                            if body.get("status").and_then(|s| s.as_str()) == Some("ok") {
                                self.iso_lev_confirmed.lock().insert(sym.clone());
                                info!(
                                    "[{}] set safe leverage {} -> {}x (isolated)",
                                    self.venue, coin, target_lev
                                );
                            } else {
                                debug!("[{}] updateLeverage {} note: {}", self.venue, coin, body);
                            }
                        }
                        Err(e) => {
                            warn!("[{}] updateLeverage {} warning: {}", self.venue, coin, e);
                        }
                    }
                }
                info!(
                    "[{}] loaded {} -> coin={} asset_id={} sz_dec={} max_lev={}x only_iso={}",
                    self.venue, sym, coin, asset_id, sz_dec, max_lev, only_iso
                );
                loaded.push(sym.clone());
            } else {
                warn!("[{}] symbol {} not found (wanted {})", self.venue, sym, want_prefixed);
            }
        }
        Ok(loaded)
    }

    /// Spawn single shared WebSocket loop handling L2 books, funding (`activeAssetCtx`),
    /// private `userFills`/`orderUpdates`, and outbound `post` action multiplexing.
    pub fn spawn_ws(
        self: &Arc<Self>,
        market_tx: mpsc::UnboundedSender<MarketEvent>,
        private_tx: Option<mpsc::UnboundedSender<PrivateEvent>>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut backoff_ms = 500u64;
            let mut deduper = FillDeduper::new(4096);
            while !*shutdown.borrow() {
                match tokio_tungstenite::connect_async(HL_WS_URL).await {
                    Ok((ws_stream, _)) => {
                        backoff_ms = 500;
                        info!("[{}] WS connected ({})", this.venue, HL_WS_URL);
                        let (mut ws_sink, mut ws_read) = ws_stream.split();
                        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
                        *this.ws_tx.write() = Some(out_tx.clone());
                        this.ws_ready.store(true, Ordering::SeqCst);

                        // Clear stale books on fresh connection
                        {
                            let mut books = this.books.write();
                            for ((v, _), b) in books.iter_mut() {
                                if *v == this.venue {
                                    b.clear();
                                }
                            }
                        }

                        // Subscribe public l2Book + activeAssetCtx (+ opt-in trades) for all loaded coins
                        let coins: Vec<String> = this.sym_to_coin.read().values().cloned().collect();
                        for coin in &coins {
                            let sub_book = json!({
                                "method": "subscribe",
                                "subscription": {"type": "l2Book", "coin": coin, "fast": true}
                            });
                            let _ = out_tx.send(sub_book.to_string());
                            let sub_ctx = json!({
                                "method": "subscribe",
                                "subscription": {"type": "activeAssetCtx", "coin": coin}
                            });
                            let _ = out_tx.send(sub_ctx.to_string());
                            if this.subscribe_trades {
                                let sub_tr = json!({
                                    "method": "subscribe",
                                    "subscription": {"type": "trades", "coin": coin}
                                });
                                let _ = out_tx.send(sub_tr.to_string());
                            }
                        }

                        // Subscribe private streams if signer is configured
                        if let (Some(signer), Some(ptx)) = (&this.signer, &private_tx) {
                            let user = &signer.query_address;
                            let _ = out_tx.send(
                                json!({
                                    "method": "subscribe",
                                    "subscription": {"type": "userFills", "user": user}
                                })
                                .to_string(),
                            );
                            let _ = out_tx.send(
                                json!({
                                    "method": "subscribe",
                                    "subscription": {"type": "orderUpdates", "user": user}
                                })
                                .to_string(),
                            );
                            this.private_ready.store(true, Ordering::SeqCst);
                            let _ = ptx.send(PrivateEvent::StreamReady(this.venue));
                        }
                        let _ = market_tx.send(MarketEvent::StreamUp(this.venue));

                        // Writer + pinger task
                        let ping_tx = out_tx.clone();
                        let mut ping_shutdown = shutdown.clone();
                        let pinger = tokio::spawn(async move {
                            let mut iv = tokio::time::interval(Duration::from_secs(5));
                            iv.tick().await;
                            loop {
                                tokio::select! {
                                    _ = iv.tick() => {
                                        if ping_tx.send(r#"{"method":"ping"}"#.to_string()).is_err() {
                                            break;
                                        }
                                    }
                                    _ = ping_shutdown.changed() => break,
                                }
                            }
                        });

                        let writer = tokio::spawn(async move {
                            while let Some(txt) = out_rx.recv().await {
                                if ws_sink.send(Message::Text(txt)).await.is_err() {
                                    break;
                                }
                            }
                        });

                        loop {
                            tokio::select! {
                                _ = shutdown.changed() => {
                                    if *shutdown.borrow() { break; }
                                }
                                frame = ws_read.next() => {
                                    match frame {
                                        Some(Ok(Message::Text(txt))) => {
                                            this.handle_ws_frame(&txt, &market_tx, private_tx.as_ref(), &mut deduper);
                                        }
                                        Some(Ok(Message::Ping(_))) => {}
                                        Some(Ok(Message::Pong(_))) => {}
                                        Some(Ok(Message::Close(_))) | None => {
                                            warn!("[{}] WS closed", this.venue);
                                            break;
                                        }
                                        Some(Err(e)) => {
                                            warn!("[{}] WS read error: {}", this.venue, e);
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }

                        pinger.abort();
                        writer.abort();
                        *this.ws_tx.write() = None;
                        this.ws_ready.store(false, Ordering::SeqCst);
                        this.private_ready.store(false, Ordering::SeqCst);
                        // Fail any pending WS post callers immediately so they can fallback
                        let waiters: Vec<_> = this.pending_posts.lock().drain().collect();
                        drop(waiters);
                        let _ = market_tx.send(MarketEvent::StreamDown(this.venue));
                        if let Some(ptx) = &private_tx {
                            let _ = ptx.send(PrivateEvent::StreamDown(this.venue));
                        }
                    }
                    Err(e) => {
                        warn!("[{}] WS connect error: {} — retry in {}ms", this.venue, e, backoff_ms);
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

    fn handle_ws_frame(
        &self,
        raw: &str,
        market_tx: &mpsc::UnboundedSender<MarketEvent>,
        private_tx: Option<&mpsc::UnboundedSender<PrivateEvent>>,
        deduper: &mut FillDeduper,
    ) {
        let v: Value = match serde_json::from_str(raw) {
            Ok(v) => v,
            Err(_) => return,
        };
        let channel = v.get("channel").and_then(|c| c.as_str()).unwrap_or("");
        let recv_ts = now_us();

        match channel {
            "pong" => {
                // Touch all books so quiet markets stay fresh on live heartbeat
                let mut books = self.books.write();
                for ((vid, _), b) in books.iter_mut() {
                    if *vid == self.venue {
                        b.touch();
                    }
                }
            }
            "post" => {
                if let Some(data) = v.get("data") {
                    if let Some(id) = data.get("id").and_then(|x| x.as_u64()) {
                        if let Some(tx) = self.pending_posts.lock().remove(&id) {
                            let _ = tx.send(data.clone());
                        }
                    }
                }
            }
            "l2Book" => {
                let data = match v.get("data") {
                    Some(d) => d,
                    None => return,
                };
                let coin = data.get("coin").and_then(|c| c.as_str()).unwrap_or("");
                let sym = match self.coin_to_sym.read().get(coin).cloned() {
                    Some(s) => s,
                    None => return,
                };
                let levels = match data.get("levels").and_then(|l| l.as_array()) {
                    Some(l) if l.len() >= 2 => l,
                    _ => return,
                };
                let parse_side = |arr: &Value| -> Vec<(f64, f64)> {
                    arr.as_array()
                        .map(|xs| {
                            xs.iter()
                                .filter_map(|x| {
                                    let px = x.get("px")?.as_str()?.parse::<f64>().ok()?;
                                    let sz = x.get("sz")?.as_str()?.parse::<f64>().ok()?;
                                    Some((px, sz))
                                })
                                .collect()
                        })
                        .unwrap_or_default()
                };
                let bids = parse_side(&levels[0]);
                let asks = parse_side(&levels[1]);
                let seq = data.get("time").and_then(|t| t.as_u64()).unwrap_or(0);
                {
                    let mut books = self.books.write();
                    if let Some(b) = books.get_mut(&(self.venue, sym.clone())) {
                        b.apply_snapshot(bids, asks, seq);
                    }
                }
                let _ = market_tx.send(MarketEvent::BookUpdated {
                    venue: self.venue,
                    symbol: sym,
                    recv_ts_us: recv_ts,
                });
            }
            "trades" => {
                if let Some(arr) = v.get("data").and_then(|d| d.as_array()) {
                    let map = self.coin_to_sym.read();
                    for t in arr {
                        let coin = t.get("coin").and_then(|c| c.as_str()).unwrap_or("");
                        let Some(sym) = map.get(coin).cloned() else {
                            continue;
                        };
                        let px = t
                            .get("px")
                            .and_then(|x| x.as_str())
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or(0.0);
                        let sz = t
                            .get("sz")
                            .and_then(|x| x.as_str())
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or(0.0);
                        if px <= 0.0 || sz <= 0.0 {
                            continue;
                        }
                        let side = match t.get("side").and_then(|s| s.as_str()) {
                            Some("B") => Side::Buy,
                            _ => Side::Sell,
                        };
                        let ts_ms = t.get("time").and_then(|x| x.as_i64()).unwrap_or_else(now_ms);
                        let _ = market_tx.send(MarketEvent::Trade {
                            venue: self.venue,
                            symbol: sym,
                            side,
                            price: px,
                            qty: sz,
                            ts_ms,
                            recv_ts_us: recv_ts,
                        });
                    }
                }
            }
            "activeAssetCtx" => {
                if let Some(data) = v.get("data") {
                    let coin = data.get("coin").and_then(|c| c.as_str()).unwrap_or("");
                    if let Some(sym) = self.coin_to_sym.read().get(coin).cloned() {
                        if let Some(ctx) = data.get("ctx") {
                            let funding = ctx
                                .get("funding")
                                .and_then(|x| x.as_str())
                                .and_then(|s| s.parse::<f64>().ok());
                            let mark_px = ctx
                                .get("markPx")
                                .and_then(|x| x.as_str())
                                .and_then(|s| s.parse::<f64>().ok());
                            if let Some(hourly_rate) = funding {
                                let _ = market_tx.send(MarketEvent::Funding(FundingUpdate {
                                    venue: self.venue,
                                    symbol: sym,
                                    hourly_rate,
                                    mark_px,
                                    recv_ts_us: recv_ts,
                                }));
                            }
                        }
                    }
                }
            }
            "userFills" => {
                let ptx = match private_tx {
                    Some(p) => p,
                    None => return,
                };
                let data = match v.get("data") {
                    Some(d) => d,
                    None => return,
                };
                // Ignore initial historical snapshot dump so we never hedge old fills!
                if data.get("isSnapshot").and_then(|x| x.as_bool()).unwrap_or(false) {
                    debug!("[{}] ignoring historical userFills snapshot", self.venue);
                    return;
                }
                if let Some(fills) = data.get("fills").and_then(|f| f.as_array()) {
                    for f in fills {
                        let coin = f.get("coin").and_then(|c| c.as_str()).unwrap_or("");
                        let sym = match self.coin_to_sym.read().get(coin).cloned() {
                            Some(s) => s,
                            None => continue,
                        };
                        let tid = f
                            .get("tid")
                            .and_then(|x| x.as_u64())
                            .map(|x| x.to_string())
                            .or_else(|| f.get("hash").and_then(|x| x.as_str()).map(|s| s.to_string()))
                            .unwrap_or_default();
                        if tid.is_empty() || !deduper.insert_if_new(format!("hl:{tid}")) {
                            continue;
                        }
                        let side = match f.get("side").and_then(|x| x.as_str()) {
                            Some("B") => Side::Buy,
                            Some("A") => Side::Sell,
                            _ => continue,
                        };
                        let qty = f
                            .get("sz")
                            .and_then(|x| x.as_str())
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or(0.0);
                        let px = f
                            .get("px")
                            .and_then(|x| x.as_str())
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or(0.0);
                        if qty <= 1e-12 || px <= 0.0 {
                            continue;
                        }
                        let fee = f
                            .get("fee")
                            .and_then(|x| x.as_str())
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or(0.0);
                        let crossed = f.get("crossed").and_then(|x| x.as_bool()).unwrap_or(false);
                        let oid = f
                            .get("oid")
                            .and_then(|x| x.as_u64())
                            .map(|x| x.to_string())
                            .unwrap_or_default();
                        let cloid = f
                            .get("cloid")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string();
                        let ex_ts_us = f.get("time").and_then(|x| x.as_i64()).unwrap_or(0) * 1000;
                        let _ = ptx.send(PrivateEvent::Fill(FillEvent {
                            venue: self.venue,
                            symbol: sym,
                            order_id: oid,
                            client_order_id: cloid,
                            trade_id: tid,
                            side,
                            qty_delta: qty,
                            price: px,
                            fee_usd: fee,
                            is_maker: !crossed,
                            exchange_ts_us: ex_ts_us,
                            recv_ts_us: recv_ts,
                        }));
                    }
                }
            }
            "orderUpdates" => {
                let ptx = match private_tx {
                    Some(p) => p,
                    None => return,
                };
                if let Some(arr) = v.get("data").and_then(|d| d.as_array()) {
                    for item in arr {
                        let status_str = item.get("status").and_then(|s| s.as_str()).unwrap_or("");
                        let o = match item.get("order") {
                            Some(o) => o,
                            None => continue,
                        };
                        let coin = o.get("coin").and_then(|c| c.as_str()).unwrap_or("");
                        let sym = match self.coin_to_sym.read().get(coin).cloned() {
                            Some(s) => s,
                            None => continue,
                        };
                        let side = match o.get("side").and_then(|s| s.as_str()) {
                            Some("B") => Side::Buy,
                            Some("A") => Side::Sell,
                            _ => continue,
                        };
                        let orig_sz = o
                            .get("origSz")
                            .and_then(|x| x.as_str())
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or(0.0);
                        let rem_sz = o
                            .get("sz")
                            .and_then(|x| x.as_str())
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or(0.0);
                        let px = o
                            .get("limitPx")
                            .and_then(|x| x.as_str())
                            .and_then(|s| s.parse::<f64>().ok())
                            .unwrap_or(0.0);
                        let oid = o
                            .get("oid")
                            .and_then(|x| x.as_u64())
                            .map(|x| x.to_string())
                            .unwrap_or_default();
                        let cloid = o
                            .get("cloid")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string();
                        let status = match status_str {
                            "open" => OrderStatus::Open,
                            "filled" => OrderStatus::Filled,
                            "canceled" | "marginCanceled" | "reduceOnlyCanceled" => OrderStatus::Canceled,
                            "rejected" => OrderStatus::Rejected,
                            s if s.contains("Rejected") => OrderStatus::Rejected,
                            _ => OrderStatus::Unknown,
                        };
                        let _ = ptx.send(PrivateEvent::OrderUpdate(OrderUpdateEvent {
                            venue: self.venue,
                            symbol: sym,
                            order_id: oid,
                            client_order_id: cloid,
                            side,
                            status,
                            price: px,
                            orig_qty: orig_sz,
                            filled_qty: (orig_sz - rem_sz).max(0.0),
                            avg_px: None,
                            reason: Some(status_str.to_string()),
                            recv_ts_us: recv_ts,
                        }));
                    }
                }
            }
            _ => {}
        }
    }

    /// Submit a signed L1 action via WS `post` (5.8ms Tokyo), falling back to warm REST `/exchange`.
    async fn send_action<T: serde::Serialize>(&self, action: T) -> Result<(Value, i64)> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("[{}] signer not initialized", self.venue))?;
        let env = signer.wrap_action(action)?;
        let t0 = now_us();

        // Fast path: WS `post`
        let maybe_ws_tx = self.ws_tx.read().clone();
        if let Some(tx) = maybe_ws_tx {
            let id = self.post_seq.fetch_add(1, Ordering::Relaxed);
            let (resp_tx, resp_rx) = oneshot::channel();
            self.pending_posts.lock().insert(id, resp_tx);
            let frame = json!({
                "method": "post",
                "id": id,
                "request": {
                    "type": "action",
                    "payload": env
                }
            });
            if tx.send(frame.to_string()).is_ok() {
                match tokio::time::timeout(Duration::from_millis(4000), resp_rx).await {
                    Ok(Ok(data)) => {
                        let rtt = now_us() - t0;
                        // Unwrap {"id": ..., "response": {"type": "action", "payload": {...}}}
                        if let Some(payload) = data.get("response").and_then(|r| r.get("payload")) {
                            return Ok((payload.clone(), rtt));
                        }
                        if let Some(r) = data.get("response") {
                            return Ok((r.clone(), rtt));
                        }
                        return Ok((data, rtt));
                    }
                    Err(_) => {
                        // WS is still open and the signed frame (with this nonce) was already sent!
                        // NEVER re-submit the exact same nonce over REST — HL may already be executing
                        // or have filled it (causing "duplicate nonce" & double-hedge hazards).
                        // Return a timeout error so `send_taker_ioc` marks `unresolved = true`.
                        self.pending_posts.lock().remove(&id);
                        warn!(
                            "[{}] WS post timeout (>4000ms) — treating action as unresolved (skipping duplicate-nonce REST resend)",
                            self.venue
                        );
                        return Err(anyhow!("WS post timeout (unresolved)"));
                    }
                    Ok(Err(_)) => {
                        // Oneshot dropped because WS closed before response -> safe to fall back to REST.
                        self.pending_posts.lock().remove(&id);
                        debug!("[{}] WS post channel dropped — falling back to REST", self.venue);
                    }
                }
            } else {
                self.pending_posts.lock().remove(&id);
            }
        }

        // Fallback: warm HTTP POST /exchange
        let resp = self
            .http
            .post(format!("{HL_API_URL}/exchange"))
            .json(&env)
            .send()
            .await?;
        let status = resp.status();
        let text = resp.text().await?;
        let rtt = now_us() - t0;
        if status.as_u16() == 429 {
            return Err(anyhow!("RATE_LIMITED: HTTP 429 {}", text));
        }
        if !status.is_success() {
            return Err(anyhow!("HTTP {}: {}", status.as_u16(), text));
        }
        Ok((serde_json::from_str(&text)?, rtt))
    }

    fn is_rate_limit_text(s: &str) -> bool {
        let low = s.to_lowercase();
        low.contains("rate limit")
            || low.contains("rate_limited")
            || low.contains("too many")
            || low.contains("congested")
            || low.contains("429")
    }

    fn parse_order_status(body: &Value, cloid: String, rtt_us: i64) -> SubmitOutcome {
        if body.get("status").and_then(|s| s.as_str()) == Some("err") {
            let msg = body
                .get("response")
                .map(|r| r.to_string())
                .unwrap_or_else(|| "err".into());
            let rl = Self::is_rate_limit_text(&msg);
            // A "duplicate nonce" response means an earlier transmission of this exact signed
            // action was already accepted by HL — treat as Unknown (unresolved) so callers
            // reconcile on-chain instead of firing a duplicate hedge!
            let dup_nonce = msg.to_lowercase().contains("duplicate nonce");
            return SubmitOutcome {
                status: if dup_nonce {
                    OrderStatus::Unknown
                } else {
                    OrderStatus::Rejected
                },
                order_id: None,
                client_order_id: cloid,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: rl,
                err: Some(msg),
                rtt_us,
            };
        }
        let st = body
            .get("response")
            .and_then(|r| r.get("data"))
            .and_then(|d| d.get("statuses"))
            .and_then(|s| s.as_array())
            .and_then(|a| a.first());
        let st = match st {
            Some(s) => s,
            None => {
                let raw = body.to_string();
                return SubmitOutcome {
                    status: OrderStatus::Unknown,
                    order_id: None,
                    client_order_id: cloid,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: Self::is_rate_limit_text(&raw),
                    err: Some(format!("malformed HL resp: {}", raw)),
                    rtt_us,
                };
            }
        };
        if let Some(resting) = st.get("resting") {
            let oid = resting.get("oid").and_then(|x| x.as_u64()).map(|x| x.to_string());
            return SubmitOutcome {
                status: OrderStatus::Open,
                order_id: oid,
                client_order_id: cloid,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                err: None,
                rtt_us,
            };
        }
        if let Some(filled) = st.get("filled") {
            let oid = filled.get("oid").and_then(|x| x.as_u64()).map(|x| x.to_string());
            let sz = filled
                .get("totalSz")
                .and_then(|x| x.as_str())
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0);
            let avg = filled
                .get("avgPx")
                .and_then(|x| x.as_str())
                .and_then(|s| s.parse::<f64>().ok());
            return SubmitOutcome {
                status: OrderStatus::Filled,
                order_id: oid,
                client_order_id: cloid,
                filled_qty: sz,
                avg_px: avg,
                rate_limited: false,
                err: None,
                rtt_us,
            };
        }
        if let Some(err) = st.get("error").and_then(|e| e.as_str()) {
            let low = err.to_lowercase();
            if low.contains("post only") || low.contains("immediately match") {
                return SubmitOutcome {
                    status: OrderStatus::WouldCross,
                    order_id: None,
                    client_order_id: cloid,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: false,
                    err: None,
                    rtt_us,
                };
            }
            let rl = Self::is_rate_limit_text(err);
            return SubmitOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                client_order_id: cloid,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: rl,
                err: Some(err.to_string()),
                rtt_us,
            };
        }
        SubmitOutcome {
            status: OrderStatus::Unknown,
            order_id: None,
            client_order_id: cloid,
            filled_qty: 0.0,
            avg_px: None,
            rate_limited: false,
            err: Some(format!("unknown HL status: {}", st)),
            rtt_us,
        }
    }

    fn parse_single_status(st: &Value, cloid: String, rtt_us: i64) -> SubmitOutcome {
        if let Some(resting) = st.get("resting") {
            let oid = resting.get("oid").and_then(|x| x.as_u64()).map(|x| x.to_string());
            return SubmitOutcome {
                status: OrderStatus::Open,
                order_id: oid,
                client_order_id: cloid,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: false,
                err: None,
                rtt_us,
            };
        }
        if let Some(filled) = st.get("filled") {
            let oid = filled.get("oid").and_then(|x| x.as_u64()).map(|x| x.to_string());
            let sz = filled
                .get("totalSz")
                .and_then(|x| x.as_str())
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0);
            let avg = filled
                .get("avgPx")
                .and_then(|x| x.as_str())
                .and_then(|s| s.parse::<f64>().ok());
            return SubmitOutcome {
                status: OrderStatus::Filled,
                order_id: oid,
                client_order_id: cloid,
                filled_qty: sz,
                avg_px: avg,
                rate_limited: false,
                err: None,
                rtt_us,
            };
        }
        if let Some(err) = st.get("error").and_then(|e| e.as_str()) {
            let low = err.to_lowercase();
            if low.contains("post only") || low.contains("immediately match") {
                return SubmitOutcome {
                    status: OrderStatus::WouldCross,
                    order_id: None,
                    client_order_id: cloid,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: false,
                    err: None,
                    rtt_us,
                };
            }
            let rl = Self::is_rate_limit_text(err);
            return SubmitOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                client_order_id: cloid,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: rl,
                err: Some(err.to_string()),
                rtt_us,
            };
        }
        SubmitOutcome {
            status: OrderStatus::Unknown,
            order_id: None,
            client_order_id: cloid,
            filled_qty: 0.0,
            avg_px: None,
            rate_limited: false,
            err: Some(format!("unknown HL status: {}", st)),
            rtt_us,
        }
    }

    fn parse_batch_statuses(body: &Value, cloids: &[String], rtt_us: i64) -> Vec<SubmitOutcome> {
        if body.get("status").and_then(|s| s.as_str()) == Some("err") {
            let msg = body
                .get("response")
                .map(|r| r.to_string())
                .unwrap_or_else(|| "err".into());
            let rl = Self::is_rate_limit_text(&msg);
            let dup_nonce = msg.to_lowercase().contains("duplicate nonce");
            return cloids
                .iter()
                .map(|c| SubmitOutcome {
                    status: if dup_nonce || rl {
                        OrderStatus::Unknown
                    } else {
                        OrderStatus::Rejected
                    },
                    order_id: None,
                    client_order_id: c.clone(),
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: rl,
                    err: Some(msg.clone()),
                    rtt_us,
                })
                .collect();
        }
        let arr = body
            .get("response")
            .and_then(|r| r.get("data"))
            .and_then(|d| d.get("statuses"))
            .and_then(|s| s.as_array());
        cloids
            .iter()
            .enumerate()
            .map(|(i, c)| match arr.and_then(|a| a.get(i)) {
                Some(st) => Self::parse_single_status(st, c.clone(), rtt_us),
                None => SubmitOutcome {
                    status: OrderStatus::Unknown,
                    order_id: None,
                    client_order_id: c.clone(),
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: false,
                    err: Some(format!("missing status[{}]: {}", i, body)),
                    rtt_us,
                },
            })
            .collect()
    }

    /// Place multiple ALO maker orders in ONE single Hyperliquid API request (2x quota efficiency).
    pub async fn batch_place_maker_alo(&self, reqs: Vec<MakerOrderReq>) -> Vec<SubmitOutcome> {
        if reqs.is_empty() {
            return Vec::new();
        }
        // Enforce safe <=2x isolated leverage before any opening order on `onlyIsolated` HIP-3 symbols
        let mut checked_iso: HashSet<&str> = HashSet::new();
        for req in &reqs {
            if !req.reduce_only && checked_iso.insert(req.symbol.as_str()) {
                if let Err(err) = self.ensure_safe_iso_leverage(&req.symbol, false).await {
                    return reqs
                        .iter()
                        .map(|r| SubmitOutcome {
                            status: OrderStatus::Rejected,
                            order_id: None,
                            client_order_id: r.client_order_id.clone(),
                            filled_qty: 0.0,
                            avg_px: None,
                            rate_limited: Self::is_rate_limit_text(&err),
                            err: Some(err.clone()),
                            rtt_us: 0,
                        })
                        .collect();
                }
            }
        }
        let mut wires = Vec::with_capacity(reqs.len());
        let mut cloids = Vec::with_capacity(reqs.len());
        let mut metas: Vec<(String, u32)> = Vec::with_capacity(reqs.len());
        {
            let specs = self.specs.read();
            for req in &reqs {
                let Some(spec) = specs.get(&(self.venue, req.symbol.clone())) else {
                    return reqs
                        .iter()
                        .map(|r| SubmitOutcome {
                            status: OrderStatus::Rejected,
                            order_id: None,
                            client_order_id: r.client_order_id.clone(),
                            filled_qty: 0.0,
                            avg_px: None,
                            rate_limited: false,
                            err: Some(format!("spec missing for {}", r.symbol)),
                            rtt_us: 0,
                        })
                        .collect();
                };
                let is_buy = matches!(req.side, Side::Buy);
                let px = spec.round_price(req.price, !is_buy);
                let qty = spec.floor_qty(req.qty);
                let cloid = self.ensure_hl_cloid(&req.client_order_id);
                wires.push(HlOrderWire {
                    a: spec.market_id as u32,
                    b: is_buy,
                    p: spec.format_price(px),
                    s: spec.format_qty(qty),
                    r: req.reduce_only,
                    t: HlOrderTypeWire {
                        limit: HlLimitTif { tif: "Alo".into() },
                    },
                    c: Some(cloid.clone()),
                });
                cloids.push(cloid);
                metas.push((req.symbol.clone(), spec.market_id as u32));
            }
        }
        let action = HlOrderAction {
            kind: "order",
            orders: wires,
            grouping: "na",
        };
        match self.send_action(action).await {
            Ok((body, rtt)) => {
                let outs = Self::parse_batch_statuses(&body, &cloids, rtt);
                let mut kc = self.known_cloids.lock();
                for ((sym, aid), out) in metas.into_iter().zip(outs.iter()) {
                    if out.status == OrderStatus::Open {
                        kc.entry(sym)
                            .or_default()
                            .push((aid, out.client_order_id.clone()));
                    }
                }
                outs
            }
            Err(e) => {
                let msg = e.to_string();
                let rl = Self::is_rate_limit_text(&msg);
                cloids
                    .into_iter()
                    .map(|c| SubmitOutcome {
                        status: if rl { OrderStatus::Unknown } else { OrderStatus::Rejected },
                        order_id: None,
                        client_order_id: c,
                        filled_qty: 0.0,
                        avg_px: None,
                        rate_limited: rl,
                        err: Some(msg.clone()),
                        rtt_us: 0,
                    })
                    .collect()
            }
        }
    }

    /// Modify multiple resting ALO maker orders in ONE single `batchModify` request (2x quota efficiency).
    pub async fn batch_modify_maker(&self, reqs: Vec<ModifyOrderReq>) -> Vec<SubmitOutcome> {
        if reqs.is_empty() {
            return Vec::new();
        }
        let mut modifies = Vec::with_capacity(reqs.len());
        let mut cloids = Vec::with_capacity(reqs.len());
        let mut metas: Vec<(String, u32, String)> = Vec::with_capacity(reqs.len());
        {
            let specs = self.specs.read();
            for req in &reqs {
                let Some(spec) = specs.get(&(self.venue, req.symbol.clone())) else {
                    return reqs
                        .iter()
                        .map(|r| SubmitOutcome {
                            status: OrderStatus::Rejected,
                            order_id: None,
                            client_order_id: r.new_client_order_id.clone(),
                            filled_qty: 0.0,
                            avg_px: None,
                            rate_limited: false,
                            err: Some(format!("spec missing for {}", r.symbol)),
                            rtt_us: 0,
                        })
                        .collect();
                };
                let is_buy = matches!(req.side, Side::Buy);
                let px = spec.round_price(req.new_price, !is_buy);
                let qty = spec.floor_qty(req.new_qty);
                let new_cloid = self.ensure_hl_cloid(&req.new_client_order_id);
                let oid_ref = if let Ok(oid_u64) = req.order_id.parse::<u64>() {
                    HlOidOrCloid::Oid(oid_u64)
                } else {
                    HlOidOrCloid::Cloid(req.old_client_order_id.clone())
                };
                modifies.push(HlModifyWire {
                    oid: oid_ref,
                    order: HlOrderWire {
                        a: spec.market_id as u32,
                        b: is_buy,
                        p: spec.format_price(px),
                        s: spec.format_qty(qty),
                        r: req.reduce_only,
                        t: HlOrderTypeWire {
                            limit: HlLimitTif { tif: "Alo".into() },
                        },
                        c: Some(new_cloid.clone()),
                    },
                });
                cloids.push(new_cloid);
                metas.push((
                    req.symbol.clone(),
                    spec.market_id as u32,
                    req.old_client_order_id.clone(),
                ));
            }
        }
        let action = HlBatchModifyAction {
            kind: "batchModify",
            modifies,
        };
        match self.send_action(action).await {
            Ok((body, rtt)) => {
                let mut outs = Self::parse_batch_statuses(&body, &cloids, rtt);
                let mut kc = self.known_cloids.lock();
                for ((sym, aid, old_c), out) in metas.into_iter().zip(outs.iter_mut()) {
                    if out.status == OrderStatus::Open {
                        let list = kc.entry(sym).or_default();
                        list.retain(|(_, c)| c != &old_c);
                        list.push((aid, out.client_order_id.clone()));
                    } else if out.rate_limited {
                        out.status = OrderStatus::Unknown;
                    }
                }
                outs
            }
            Err(e) => {
                let msg = e.to_string();
                let rl = Self::is_rate_limit_text(&msg);
                cloids
                    .into_iter()
                    .map(|c| SubmitOutcome {
                        status: if rl { OrderStatus::Unknown } else { OrderStatus::Rejected },
                        order_id: None,
                        client_order_id: c,
                        filled_qty: 0.0,
                        avg_px: None,
                        rate_limited: rl,
                        err: Some(msg.clone()),
                        rtt_us: 0,
                    })
                    .collect()
            }
        }
    }

    /// Cancel multiple orders by `(symbol, order_id_opt, cloid)` in ONE single HL API request.
    pub async fn batch_cancel_by_cloid(&self, items: Vec<(String, String)>) -> Result<(), String> {
        if items.is_empty() {
            return Ok(());
        }
        let mut cancels = Vec::with_capacity(items.len());
        {
            let specs = self.specs.read();
            for (sym, cloid) in &items {
                if let Some(spec) = specs.get(&(self.venue, sym.clone())) {
                    cancels.push(HlCancelByCloidItem {
                        asset: spec.market_id as u32,
                        cloid: cloid.clone(),
                    });
                }
            }
        }
        if cancels.is_empty() {
            return Ok(());
        }
        let act = HlCancelByCloidAction {
            kind: "cancelByCloid",
            cancels,
        };
        let res = self.send_action(act).await;
        {
            let mut kc = self.known_cloids.lock();
            for (sym, cloid) in &items {
                if let Some(list) = kc.get_mut(sym) {
                    list.retain(|(_, c)| c != cloid);
                }
            }
        }
        match res {
            Ok((body, _)) => {
                if body.get("status").and_then(|s| s.as_str()) == Some("ok") {
                    Ok(())
                } else {
                    Err(body.to_string())
                }
            }
            Err(e) => Err(e.to_string()),
        }
    }

    /// Detailed batch cancel returning per-item confirmation (`Ok(())` if canceled or already gone,
    /// `Err(msg)` if the exchange rejected/failed to cancel so OMS retains `Canceling` state!).
    pub async fn batch_cancel_by_cloid_detailed(
        &self,
        items: Vec<(String, String)>,
    ) -> Result<Vec<Result<(), String>>, String> {
        if items.is_empty() {
            return Ok(Vec::new());
        }
        let mut cancels = Vec::with_capacity(items.len());
        let mut idx_map = Vec::with_capacity(items.len());
        {
            let specs = self.specs.read();
            for (i, (sym, cloid)) in items.iter().enumerate() {
                if let Some(spec) = specs.get(&(self.venue, sym.clone())) {
                    cancels.push(HlCancelByCloidItem {
                        asset: spec.market_id as u32,
                        cloid: cloid.clone(),
                    });
                    idx_map.push(i);
                }
            }
        }
        let mut out: Vec<Result<(), String>> = vec![Err("spec missing".into()); items.len()];
        if cancels.is_empty() {
            return Ok(out);
        }
        let act = HlCancelByCloidAction {
            kind: "cancelByCloid",
            cancels,
        };
        let (body, _) = self.send_action(act).await.map_err(|e| e.to_string())?;
        if body.get("status").and_then(|s| s.as_str()) != Some("ok") {
            return Err(body.to_string());
        }
        let statuses = body
            .pointer("/response/data/statuses")
            .and_then(|v| v.as_array());
        let mut kc = self.known_cloids.lock();
        for (pos, &orig_i) in idx_map.iter().enumerate() {
            let item_res = match statuses.and_then(|arr| arr.get(pos)) {
                Some(st) if st.as_str() == Some("success") => Ok(()),
                Some(st) => {
                    if let Some(err_s) = st.get("error").and_then(|e| e.as_str()) {
                        let low = err_s.to_lowercase();
                        if low.contains("already canceled")
                            || low.contains("never placed")
                            || low.contains("already filled")
                        {
                            Ok(())
                        } else {
                            Err(err_s.to_string())
                        }
                    } else {
                        Ok(())
                    }
                }
                None => Ok(()),
            };
            if item_res.is_ok() {
                let (sym, cloid) = &items[orig_i];
                if let Some(list) = kc.get_mut(sym) {
                    list.retain(|(_, c)| c != cloid);
                }
            }
            out[orig_i] = item_res;
        }
        Ok(out)
    }

    /// Read-only HL `frontendOpenOrders` query for startup/reconnect/cancel reconciliation.
    pub async fn fetch_open_orders(&self) -> Result<Vec<HlOpenOrder>> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("[{}] signer not initialized", self.venue))?;
        let payload = if self.dex.is_empty() {
            json!({"type": "frontendOpenOrders", "user": signer.query_address})
        } else {
            json!({"type": "frontendOpenOrders", "user": signer.query_address, "dex": self.dex})
        };
        let oo = self.post_info(&payload).await?;
        let mut out = Vec::new();
        if let Some(arr) = oo.as_array() {
            let c2s = self.coin_to_sym.read();
            for o in arr {
                let coin = o.get("coin").and_then(|c| c.as_str()).unwrap_or("");
                let sym = c2s
                    .get(coin)
                    .cloned()
                    .unwrap_or_else(|| coin.split(':').last().unwrap_or(coin).to_string());
                let oid = o
                    .get("oid")
                    .and_then(|v| v.as_u64())
                    .map(|n| n.to_string())
                    .unwrap_or_default();
                let cloid = o
                    .get("cloid")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let side = match o.get("side").and_then(|v| v.as_str()).unwrap_or("") {
                    "B" => Side::Buy,
                    _ => Side::Sell,
                };
                let price = o
                    .get("limitPx")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let qty = o
                    .get("sz")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                let orig_qty = o
                    .get("origSz")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(qty);
                let reduce_only = o
                    .get("reduceOnly")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if !oid.is_empty() && qty > 0.0 {
                    out.push(HlOpenOrder {
                        symbol: sym,
                        order_id: oid,
                        cloid,
                        side,
                        price,
                        qty,
                        orig_qty,
                        reduce_only,
                    });
                }
            }
        }
        Ok(out)
    }

    /// Read-only HL `userFees` query: returns account base perp `(maker_bps, taker_bps)`.
    pub async fn fetch_user_fees(&self, user_override: Option<&str>) -> Result<(f64, f64)> {
        let user = if let Some(u) = user_override.filter(|s| !s.trim().is_empty()) {
            u.trim().to_string()
        } else {
            self.signer
                .as_ref()
                .map(|s| s.query_address.clone())
                .ok_or_else(|| anyhow!("[{}] user address missing for userFees", self.venue))?
        };
        let resp = self
            .post_info(&json!({"type": "userFees", "user": user}))
            .await?;
        let add = resp
            .get("userAddRate")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<f64>().ok())
            .or_else(|| resp.get("userAddRate").and_then(|v| v.as_f64()))
            .ok_or_else(|| anyhow!("userAddRate missing in userFees"))?;
        let cross = resp
            .get("userCrossRate")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<f64>().ok())
            .or_else(|| resp.get("userCrossRate").and_then(|v| v.as_f64()))
            .ok_or_else(|| anyhow!("userCrossRate missing in userFees"))?;
        Ok((add * 1e4, cross * 1e4))
    }

    /// Read-only HL `userRateLimit` query: returns `(nRequestsUsed, nRequestsCap, cumVlm)`.
    pub async fn fetch_user_rate_limit(&self) -> Result<(u64, u64, f64)> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("[{}] signer not initialized", self.venue))?;
        let rl = self
            .post_info(&json!({"type": "userRateLimit", "user": signer.query_address}))
            .await?;
        let used = rl.get("nRequestsUsed").and_then(|v| v.as_u64()).unwrap_or(0);
        let cap = rl.get("nRequestsCap").and_then(|v| v.as_u64()).unwrap_or(0);
        let cum_vlm = rl
            .get("cumVlm")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<f64>().ok())
            .or_else(|| rl.get("cumVlm").and_then(|v| v.as_f64()))
            .unwrap_or(0.0);
        Ok((used, cap, cum_vlm))
    }

    pub fn next_cloid(&self) -> String {
        self.signer
            .as_ref()
            .map(|s| s.next_cloid())
            .unwrap_or_else(|| format!("0x{:032x}", now_ms() as u64))
    }

    fn ensure_hl_cloid(&self, raw: &str) -> String {
        if raw.starts_with("0x") && raw.len() == 34 {
            raw.to_string()
        } else {
            self.next_cloid()
        }
    }

    /// Lazy fallback guard: if an `onlyIsolated` HIP-3 symbol was not yet confirmed at <=2x isolated
    /// leverage on boot (e.g., transient error or quota pause at boot), set 2x isolated right before
    /// placing an opening order so it can never open at 3x+ (~29.8% liq dist) and trip `liq_distance_guard`.
    /// Fails closed (`Err`) if leverage confirmation fails so we never open at unsafe default leverage.
    async fn ensure_safe_iso_leverage(&self, sym: &str, reduce_only: bool) -> Result<(), String> {
        if reduce_only || !self.only_iso_syms.read().contains(sym) {
            return Ok(());
        }
        if self.iso_lev_confirmed.lock().contains(sym) {
            return Ok(());
        }
        let spec_opt = self.specs.read().get(&(self.venue, sym.to_string())).cloned();
        let Some(spec) = spec_opt else {
            return Err(format!("spec missing for onlyIsolated symbol {}", sym));
        };
        let target_lev = isolated_target_leverage(spec.max_leverage);
        let act = HlUpdateLeverageAction {
            kind: "updateLeverage",
            asset: spec.market_id as u32,
            is_cross: false,
            leverage: target_lev,
        };
        match self.send_action(act).await {
            Ok((body, _)) if body.get("status").and_then(|s| s.as_str()) == Some("ok") => {
                self.iso_lev_confirmed.lock().insert(sym.to_string());
                info!(
                    "[{}] lazy-set safe leverage {} -> {}x (isolated) before open",
                    self.venue, spec.venue_symbol, target_lev
                );
                Ok(())
            }
            Ok((body, _)) => {
                let msg = format!(
                    "refusing open on onlyIsolated {}: updateLeverage rejected ({})",
                    spec.venue_symbol, body
                );
                warn!("[{}] {}", self.venue, msg);
                Err(msg)
            }
            Err(e) => {
                let msg = format!(
                    "refusing open on onlyIsolated {}: updateLeverage error ({})",
                    spec.venue_symbol, e
                );
                warn!("[{}] {}", self.venue, msg);
                Err(msg)
            }
        }
    }
}

#[async_trait]
impl ExchangeAdapter for HyperliquidAdapter {
    fn venue_id(&self) -> VenueId {
        self.venue
    }

    fn opening_leverage(&self, symbol: &str, market_max: f64) -> f64 {
        if self.only_iso_syms.read().contains(symbol) {
            f64::from(isolated_target_leverage(market_max))
        } else {
            market_max
        }
    }

    fn supports_maker(&self) -> bool {
        self.signer.is_some()
    }

    fn is_ready_to_trade(&self) -> bool {
        self.signer.is_some() && self.ws_ready.load(Ordering::Relaxed)
    }

    async fn place_maker_alo(&self, req: MakerOrderReq) -> SubmitOutcome {
        if let Err(err) = self.ensure_safe_iso_leverage(&req.symbol, req.reduce_only).await {
            return SubmitOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                client_order_id: req.client_order_id,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: Self::is_rate_limit_text(&err),
                err: Some(err),
                rtt_us: 0,
            };
        }
        let spec = match self.specs.read().get(&(self.venue, req.symbol.clone())).cloned() {
            Some(s) => s,
            None => {
                return SubmitOutcome {
                    status: OrderStatus::Rejected,
                    order_id: None,
                    client_order_id: req.client_order_id,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: false,
                    err: Some(format!("spec missing for {}", req.symbol)),
                    rtt_us: 0,
                };
            }
        };
        let is_buy = matches!(req.side, Side::Buy);
        let px = spec.round_price(req.price, !is_buy);
        let qty = spec.floor_qty(req.qty);
        let cloid = self.ensure_hl_cloid(&req.client_order_id);
        let wire = HlOrderWire {
            a: spec.market_id as u32,
            b: is_buy,
            p: spec.format_price(px),
            s: spec.format_qty(qty),
            r: req.reduce_only,
            t: HlOrderTypeWire {
                limit: HlLimitTif { tif: "Alo".into() },
            },
            c: Some(cloid.clone()),
        };
        let action = HlOrderAction {
            kind: "order",
            orders: vec![wire],
            grouping: "na",
        };
        match self.send_action(action).await {
            Ok((body, rtt)) => {
                let out = Self::parse_order_status(&body, cloid.clone(), rtt);
                if out.status == OrderStatus::Open {
                    self.known_cloids
                        .lock()
                        .entry(req.symbol)
                        .or_default()
                        .push((spec.market_id as u32, cloid));
                }
                out
            }
            Err(e) => {
                let msg = e.to_string();
                let rl = Self::is_rate_limit_text(&msg);
                SubmitOutcome {
                    status: OrderStatus::Rejected,
                    order_id: None,
                    client_order_id: cloid,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: rl,
                    err: Some(msg),
                    rtt_us: 0,
                }
            }
        }
    }

    async fn modify_maker(&self, req: ModifyOrderReq) -> SubmitOutcome {
        let spec = match self.specs.read().get(&(self.venue, req.symbol.clone())).cloned() {
            Some(s) => s,
            None => {
                return SubmitOutcome {
                    status: OrderStatus::Rejected,
                    order_id: None,
                    client_order_id: req.new_client_order_id,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: false,
                    err: Some("spec missing".into()),
                    rtt_us: 0,
                };
            }
        };
        let is_buy = matches!(req.side, Side::Buy);
        let px = spec.round_price(req.new_price, !is_buy);
        let qty = spec.floor_qty(req.new_qty);
        let new_cloid = self.ensure_hl_cloid(&req.new_client_order_id);
        let oid_ref = if let Ok(oid_u64) = req.order_id.parse::<u64>() {
            HlOidOrCloid::Oid(oid_u64)
        } else {
            HlOidOrCloid::Cloid(req.old_client_order_id.clone())
        };
        let action = HlBatchModifyAction {
            kind: "batchModify",
            modifies: vec![HlModifyWire {
                oid: oid_ref,
                order: HlOrderWire {
                    a: spec.market_id as u32,
                    b: is_buy,
                    p: spec.format_price(px),
                    s: spec.format_qty(qty),
                    r: req.reduce_only,
                    t: HlOrderTypeWire {
                        limit: HlLimitTif { tif: "Alo".into() },
                    },
                    c: Some(new_cloid.clone()),
                },
            }],
        };
        match self.send_action(action).await {
            Ok((body, rtt)) => {
                let mut out = Self::parse_order_status(&body, new_cloid.clone(), rtt);
                if out.status == OrderStatus::Open {
                    let mut kc = self.known_cloids.lock();
                    let list = kc.entry(req.symbol).or_default();
                    list.retain(|(_, c)| c != &req.old_client_order_id);
                    list.push((spec.market_id as u32, new_cloid));
                } else if out.rate_limited {
                    // Old resting order is still live on HL when modify is rate-limited/congested!
                    out.status = OrderStatus::Unknown;
                }
                out
            }
            Err(e) => {
                let msg = e.to_string();
                let rl = Self::is_rate_limit_text(&msg);
                SubmitOutcome {
                    status: if rl { OrderStatus::Unknown } else { OrderStatus::Rejected },
                    order_id: None,
                    client_order_id: new_cloid,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: rl,
                    err: Some(msg),
                    rtt_us: 0,
                }
            }
        }
    }

    async fn cancel_order(&self, symbol: &str, order_id: &str, client_order_id: &str) -> Result<(), String> {
        let spec = self
            .specs
            .read()
            .get(&(self.venue, symbol.to_string()))
            .cloned()
            .ok_or_else(|| "spec missing".to_string())?;
        let res = if let Ok(oid) = order_id.parse::<u64>() {
            let act = HlCancelAction {
                kind: "cancel",
                cancels: vec![HlCancelItem {
                    a: spec.market_id as u32,
                    o: oid,
                }],
            };
            self.send_action(act).await
        } else {
            let act = HlCancelByCloidAction {
                kind: "cancelByCloid",
                cancels: vec![HlCancelByCloidItem {
                    asset: spec.market_id as u32,
                    cloid: client_order_id.to_string(),
                }],
            };
            self.send_action(act).await
        };
        if let Some(list) = self.known_cloids.lock().get_mut(symbol) {
            list.retain(|(_, c)| c != client_order_id);
        }
        match res {
            Ok((body, _)) => {
                if body.get("status").and_then(|s| s.as_str()) == Some("ok") {
                    Ok(())
                } else {
                    Err(body.to_string())
                }
            }
            Err(e) => Err(e.to_string()),
        }
    }

    async fn cancel_all(&self, symbol: Option<&str>) -> Result<(), String> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| "signer missing".to_string())?;
        // Query live open orders on this dex so we never miss an untracked resting order
        let payload = if self.dex.is_empty() {
            json!({"type": "frontendOpenOrders", "user": signer.query_address})
        } else {
            json!({"type": "frontendOpenOrders", "user": signer.query_address, "dex": self.dex})
        };
        let oo = self.post_info(&payload).await.map_err(|e| e.to_string())?;
        let mut cancels = Vec::new();
        if let Some(arr) = oo.as_array() {
            for o in arr {
                let coin = o.get("coin").and_then(|c| c.as_str()).unwrap_or("");
                let sym = match self.coin_to_sym.read().get(coin).cloned() {
                    Some(s) => s,
                    None => continue,
                };
                if let Some(filter) = symbol {
                    if sym != filter {
                        continue;
                    }
                }
                if let (Some(oid), Some(spec)) = (
                    o.get("oid").and_then(|x| x.as_u64()),
                    self.specs.read().get(&(self.venue, sym)).cloned(),
                ) {
                    cancels.push(HlCancelItem {
                        a: spec.market_id as u32,
                        o: oid,
                    });
                }
            }
        }
        if cancels.is_empty() {
            return Ok(());
        }
        let act = HlCancelAction {
            kind: "cancel",
            cancels,
        };
        let (body, _) = self.send_action(act).await.map_err(|e| e.to_string())?;
        if body.get("status").and_then(|s| s.as_str()) == Some("ok") {
            if let Some(s) = symbol {
                self.known_cloids.lock().remove(s);
            } else {
                self.known_cloids.lock().clear();
            }
            Ok(())
        } else {
            Err(body.to_string())
        }
    }

    async fn send_taker_ioc(&self, req: TakerOrderReq) -> TakerOutcome {
        let send_ts = now_us();
        if let Err(err) = self.ensure_safe_iso_leverage(&req.symbol, req.reduce_only).await {
            return TakerOutcome {
                status: OrderStatus::Rejected,
                order_id: None,
                filled_qty: 0.0,
                avg_px: None,
                rate_limited: Self::is_rate_limit_text(&err),
                margin_rejected: false,
                unresolved: false,
                err: Some(err),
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
        let px = spec.round_price(req.limit_px, is_buy);
        let qty = spec.floor_qty(req.qty);
        let cloid = self.ensure_hl_cloid(&req.client_order_id);
        let action = HlOrderAction {
            kind: "order",
            orders: vec![HlOrderWire {
                a: spec.market_id as u32,
                b: is_buy,
                p: spec.format_price(px),
                s: spec.format_qty(qty),
                r: req.reduce_only,
                t: HlOrderTypeWire {
                    limit: HlLimitTif { tif: "Ioc".into() },
                },
                c: Some(cloid.clone()),
            }],
            grouping: "na",
        };
        match self.send_action(action).await {
            Ok((body, rtt)) => {
                let done_ts = now_us();
                let out = Self::parse_order_status(&body, cloid, rtt);
                let margin_rej = out
                    .err
                    .as_deref()
                    .map(|s| s.to_lowercase().contains("margin"))
                    .unwrap_or(false);
                let status = if out.status == OrderStatus::WouldCross {
                    OrderStatus::Canceled
                } else {
                    out.status
                };
                TakerOutcome {
                    status,
                    order_id: out.order_id,
                    filled_qty: out.filled_qty,
                    avg_px: out.avg_px,
                    rate_limited: out.rate_limited,
                    margin_rejected: margin_rej,
                    unresolved: status == OrderStatus::Unknown,
                    err: out.err,
                    send_ts_us: send_ts,
                    ack_ts_us: done_ts,
                    fill_ts_us: done_ts,
                }
            }
            Err(e) => {
                let done_ts = now_us();
                let msg = e.to_string();
                TakerOutcome {
                    status: OrderStatus::Rejected,
                    order_id: None,
                    filled_qty: 0.0,
                    avg_px: None,
                    rate_limited: msg.contains("RATE_LIMITED"),
                    margin_rejected: msg.to_lowercase().contains("margin"),
                    unresolved: msg.contains("timeout"),
                    err: Some(msg),
                    send_ts_us: send_ts,
                    ack_ts_us: done_ts,
                    fill_ts_us: done_ts,
                }
            }
        }
    }

    async fn fetch_account_snapshot(&self) -> Result<AccountSnapshot> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("[{}] signer missing", self.venue))?;
        let user = &signer.query_address;

        // 1. Perp clearinghouse state for this dex (positions + margin used)
        let ch_payload = if self.dex.is_empty() {
            json!({"type": "clearinghouseState", "user": user})
        } else {
            json!({"type": "clearinghouseState", "user": user, "dex": self.dex})
        };
        let ch = self.post_info(&ch_payload).await?;
        let ms = ch.get("marginSummary");
        let ch_eq = ms
            .and_then(|m| m.get("accountValue"))
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        let margin_used = ms
            .and_then(|m| m.get("totalMarginUsed"))
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        let ch_free = ch
            .get("withdrawable")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);

        let mut positions = Vec::new();
        if let Some(arr) = ch.get("assetPositions").and_then(|a| a.as_array()) {
            for ap in arr {
                let p = match ap.get("position") {
                    Some(p) => p,
                    None => continue,
                };
                let coin = p.get("coin").and_then(|c| c.as_str()).unwrap_or("");
                let sym = match self.coin_to_sym.read().get(coin).cloned() {
                    Some(s) => s,
                    None => coin.split(':').last().unwrap_or(coin).to_string(),
                };
                let szi = p
                    .get("szi")
                    .and_then(|x| x.as_str())
                    .and_then(|s| s.parse::<f64>().ok())
                    .unwrap_or(0.0);
                if szi.abs() > 1e-12 {
                    positions.push(VenuePosition {
                        symbol: sym,
                        size: szi,
                        entry_px: p.get("entryPx").and_then(|x| x.as_str()).and_then(|s| s.parse().ok()),
                        unrealized_pnl: p
                            .get("unrealizedPnl")
                            .and_then(|x| x.as_str())
                            .and_then(|s| s.parse().ok()),
                        liq_px: p
                            .get("liquidationPx")
                            .and_then(|x| x.as_str())
                            .and_then(|s| s.parse().ok()),
                    });
                }
            }
        }

        // 2. Unified account: MUST succeed fetching spotClearinghouseState (never silently drop
        // spot USDC on HTTP 429, which would falsely look like a -$750 drawdown and trip Level-4 HALT!).
        //
        // Verified empirically on live HL Unified Accounts (to 6 decimal places!):
        //   - `spot.total` ALREADY equals the complete real-time unified HL equity (cash + margin + live uPnL + funding).
        //   - `spot.hold` equals `totalMarginUsed` across perp sub-accounts (`dex=""` + `dex="io"`).
        //   - Meanwhile `ch_eq` (`clearinghouseState.accountValue`) ALSO reflects `marginUsed + uPnL`.
        //   - Therefore adding `ch_eq + (spot.total - spot.hold)` DOUBLE-COUNTS every dollar of perp uPnL!
        // Exact Unified Account invariant:
        //   - Primary unified reporter (`include_spot_in_equity = true`):  `equity = spot.total`, `free = (spot.total - spot.hold).max(0.0)`
        //   - Secondary sub-account (`include_spot_in_equity = false`):    `equity = 0.0`,        `free = (spot.total - spot.hold).max(0.0)`
        //   - Legacy non-unified account (`spot.total == 0.0`):            `equity = ch_eq`,      `free = ch_free`
        let spot = self
            .post_info(&json!({"type": "spotClearinghouseState", "user": user}))
            .await?;
        let mut spot_total = 0.0;
        let mut spot_hold = 0.0;
        if let Some(bals) = spot.get("balances").and_then(|b| b.as_array()) {
            for b in bals {
                if b.get("coin").and_then(|c| c.as_str()) == Some("USDC") {
                    spot_total = b
                        .get("total")
                        .and_then(|x| x.as_str())
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(0.0);
                    spot_hold = b
                        .get("hold")
                        .and_then(|x| x.as_str())
                        .and_then(|s| s.parse::<f64>().ok())
                        .unwrap_or(0.0);
                    break;
                }
            }
        }
        let (equity, free) = compute_hl_unified_equity(
            self.include_spot_in_equity,
            ch_eq,
            ch_free,
            spot_total,
            spot_hold,
        );

        Ok(AccountSnapshot {
            venue: Some(self.venue),
            equity_usd: equity,
            free_collateral_usd: free,
            margin_used_usd: margin_used,
            positions,
            ts_us: now_us(),
        })
    }
}

/// Exact Hyperliquid Unified vs Legacy equity calculator (unit-tested against live 6-decimal samples).
pub fn compute_hl_unified_equity(
    include_spot_in_equity: bool,
    ch_eq: f64,
    ch_free: f64,
    spot_total: f64,
    spot_hold: f64,
) -> (f64, f64) {
    if spot_total > 1e-6 {
        let free = (spot_total - spot_hold).max(0.0);
        let eq = if include_spot_in_equity { spot_total } else { 0.0 };
        (eq, free)
    } else {
        (ch_eq, ch_free)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hl_unified_equity_does_not_double_count_upnl() {
        // Real live HL Unified Account snapshot during STRK -2.1378 uPnL:
        // SPOT.total = 762.754113 (already includes -2.1378 uPnL!), SPOT.hold = 36.43542, MAIN.eq = 33.933436
        let (io_eq, io_free) = compute_hl_unified_equity(true, 0.0, 0.0, 762.754113, 36.43542);
        let (main_eq, main_free) = compute_hl_unified_equity(false, 33.933436, 0.0, 762.754113, 36.43542);
        assert!((io_eq + main_eq - 762.754113).abs() < 1e-6);
        assert!((io_free - (762.754113 - 36.43542)).abs() < 1e-6);
        assert!((main_free - io_free).abs() < 1e-6);
    }

    #[tokio::test]
    async fn isolated_margin_budget_matches_order_leverage() {
        let adp = HyperliquidAdapter::new(
            VenueId::HlXyz,
            "xyz".to_string(),
            None,
            Arc::new(RwLock::new(HashMap::new())),
            Arc::new(RwLock::new(HashMap::new())),
        );
        adp.only_iso_syms.write().insert("SOXL".to_string());
        assert_eq!(adp.opening_leverage("SOXL", 10.0), 2.0);
        assert_eq!(adp.opening_leverage("SOXL", 15.0), 2.0);
        assert_eq!(adp.opening_leverage("SOXL", 4.0), 1.0);
        assert_eq!(adp.opening_leverage("CROSS", 10.0), 10.0);
    }

    #[tokio::test]
    async fn test_batch_place_fails_closed_on_unconfirmed_only_isolated_open() {
        let books: SharedBooks = Arc::new(RwLock::new(HashMap::new()));
        let specs: SharedSpecs = Arc::new(RwLock::new(HashMap::new()));
        let adp = HyperliquidAdapter::new(
            VenueId::EntropyIo,
            "io".to_string(),
            None,
            books,
            specs,
        );
        adp.only_iso_syms.write().insert("PRL".to_string());
        let outs = adp
            .batch_place_maker_alo(vec![MakerOrderReq {
                symbol: "PRL".to_string(),
                side: Side::Buy,
                price: 1.5,
                qty: 10.0,
                reduce_only: false,
                client_order_id: "0x01".to_string(),
            }])
            .await;
        assert_eq!(outs.len(), 1);
        assert_eq!(outs[0].status, OrderStatus::Rejected);
        assert!(
            outs[0]
                .err
                .as_deref()
                .unwrap_or("")
                .contains("onlyIsolated")
        );
    }
}
