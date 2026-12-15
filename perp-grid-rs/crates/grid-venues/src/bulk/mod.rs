pub mod signer;

use crate::traits::{
    FillDeduper, GridVenue, PlaceLimitReq, PlaceNativeStopReq, SharedBbos, SharedSpecs,
    SlidingPacer, SubmitOutcome, VenueEvent,
};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use grid_core::{
    now_ms, AccountSnapshot, Candle, ExchangeOrder, FillEvent, FundingEvent, InstrumentSpec,
    MarketBbo, MarketSnapshotMeta, OrderPolicy, PositionSnapshot, Side, VenueId,
};
use parking_lot::Mutex;
use reqwest::Client;
use serde_json::{json, Value};
use signer::{BulkSigner, BulkTif};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};

pub const BULK_MAINNET_REST: &str = "https://mainnet-api1.bulk.trade";
pub const BULK_MAINNET_WS: &str = "wss://mainnet-ws1.bulk.trade";
pub const BULK_TESTNET_REST: &str = "https://exchange-api.bulk.trade";
pub const BULK_TESTNET_WS: &str = "wss://exchange-ws1.bulk.trade";

pub struct BulkVenue {
    http: Client,
    rest_url: String,
    ws_url: String,
    owner: Option<String>,
    signer: Option<Arc<BulkSigner>>,
    specs: SharedSpecs,
    bbos: SharedBbos,
    read_pacer: SlidingPacer,
    write_pacer: SlidingPacer,
    stream_ok: Arc<AtomicBool>,
    deduper: Arc<Mutex<FillDeduper>>,
}

impl BulkVenue {
    pub fn new(
        is_mainnet: bool,
        owner: Option<String>,
        secret_b58: Option<&str>,
        specs: SharedSpecs,
        bbos: SharedBbos,
    ) -> Result<Self> {
        let signer = match secret_b58 {
            Some(s) if !s.trim().is_empty() => {
                Some(Arc::new(BulkSigner::from_base58(s, is_mainnet)?))
            }
            _ => None,
        };
        let resolved_owner = owner
            .filter(|s| !s.trim().is_empty())
            .or_else(|| signer.as_ref().map(|s| s.pubkey_b58.clone()));

        let http = Client::builder()
            .pool_idle_timeout(Duration::from_secs(60))
            .tcp_keepalive(Duration::from_secs(20))
            .timeout(Duration::from_secs(12))
            .user_agent("perp-grid-rs/0.1")
            .build()?;

        Ok(Self {
            http,
            rest_url: if is_mainnet {
                BULK_MAINNET_REST.into()
            } else {
                BULK_TESTNET_REST.into()
            },
            ws_url: if is_mainnet {
                BULK_MAINNET_WS.into()
            } else {
                BULK_TESTNET_WS.into()
            },
            owner: resolved_owner,
            signer,
            specs,
            bbos,
            // Respect Bulk's ~1 req/s pacing cleanly without ever starving
            read_pacer: SlidingPacer::new(10, Duration::from_secs(10), Duration::from_millis(950)),
            write_pacer: SlidingPacer::new(10, Duration::from_secs(10), Duration::from_millis(950)),
            stream_ok: Arc::new(AtomicBool::new(false)),
            deduper: Arc::new(Mutex::new(FillDeduper::new(4096))),
        })
    }

    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    async fn post_account(&self, payload: Value) -> Result<Value> {
        self.read_pacer.acquire().await;
        let resp = self
            .http
            .post(format!("{}/api/v1/account", self.rest_url))
            .json(&payload)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status == 429 {
            self.read_pacer.note_cooldown(Duration::from_secs(20));
            return Err(anyhow!("bulk /api/v1/account rate limited (429)"));
        }
        let body: Value = resp.json().await?;
        if status != 200 && status != 206 {
            return Err(anyhow!("bulk /api/v1/account HTTP {status}: {body}"));
        }
        if let Some(err) = body.get("error") {
            return Err(anyhow!("bulk account error: {err}"));
        }
        Ok(body)
    }

    async fn post_order_tx(&self, body: &Value) -> Result<(u16, Value)> {
        self.write_pacer.acquire().await;
        let resp = self
            .http
            .post(format!("{}/api/v1/order", self.rest_url))
            .json(body)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status == 429 {
            self.write_pacer.note_cooldown(Duration::from_secs(20));
            return Ok((429, json!({"error": "rate_limited"})));
        }
        let val: Value = resp.json().await.unwrap_or_else(|_| json!({}));
        Ok((status, val))
    }

    async fn fetch_full_account_raw(&self) -> Result<Value> {
        let owner = self
            .owner
            .as_deref()
            .ok_or_else(|| anyhow!("Bulk owner pubkey not configured"))?;
        let data = self
            .post_account(json!({ "type": "fullAccount", "user": owner }))
            .await?;
        let full = data
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|row| row.get("fullAccount"))
            .cloned()
            .ok_or_else(|| anyhow!("unexpected bulk fullAccount payload"))?;
        Ok(full)
    }
}

fn j_f64(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn parse_bulk_open_orders(full: &Value) -> Vec<ExchangeOrder> {
    let mut out = Vec::new();
    let Some(arr) = full.get("openOrders").and_then(|v| v.as_array()) else {
        return out;
    };
    let ts = now_ms();
    for row in arr {
        if row.get("iso").and_then(|v| v.as_bool()).unwrap_or(false) {
            continue;
        }
        let sym = row
            .get("symbol")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let oid = row
            .get("orderId")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if sym.is_empty() || oid.is_empty() {
            continue;
        }
        let otype = row
            .get("orderType")
            .and_then(|v| v.as_str())
            .unwrap_or("limit");
        let is_stop = otype == "stop";
        let orig_sz = j_f64(row.get("originalSize").or_else(|| row.get("size")));
        let filled = j_f64(row.get("filledSize").or_else(|| row.get("executedSize"))).abs();
        let side = if let Some(s) = row.get("side").and_then(|v| v.as_str()) {
            if s.eq_ignore_ascii_case("buy") || s.eq_ignore_ascii_case("b") {
                Side::Buy
            } else {
                Side::Sell
            }
        } else if orig_sz >= 0.0 {
            Side::Buy
        } else {
            Side::Sell
        };
        let trigger_px = row
            .get("trigger")
            .and_then(|t| t.get("px"))
            .map(|v| j_f64(Some(v)))
            .filter(|&p| p > 0.0);
        let px = if is_stop {
            trigger_px.unwrap_or_else(|| j_f64(row.get("price")))
        } else {
            j_f64(row.get("price"))
        };
        let reduce_only = is_stop
            || row
                .get("reduceOnly")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        out.push(ExchangeOrder {
            venue: VenueId::Bulk,
            symbol: sym,
            order_id: oid,
            client_order_id: None,
            side,
            price: px,
            qty: orig_sz.abs(),
            filled_qty: filled,
            reduce_only,
            is_stop,
            trigger_price: trigger_px,
            status: row
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("open")
                .to_string(),
            ts_ms: ts,
        });
    }
    out
}

#[async_trait]
impl GridVenue for BulkVenue {
    fn venue_id(&self) -> VenueId {
        VenueId::Bulk
    }

    fn has_credentials(&self) -> bool {
        self.signer.is_some()
    }

    fn is_stream_healthy(&self) -> bool {
        self.stream_ok.load(Ordering::Relaxed)
    }

    fn supports_client_order_id(&self) -> bool {
        false
    }

    async fn load_markets(&self) -> Result<Vec<InstrumentSpec>> {
        self.read_pacer.acquire().await;
        let rows: Value = self
            .http
            .get(format!("{}/api/v1/exchangeInfo", self.rest_url))
            .send()
            .await?
            .json()
            .await?;
        let arr = rows
            .as_array()
            .ok_or_else(|| anyhow!("bulk exchangeInfo not array"))?;
        let mut specs_out = Vec::new();
        let mut guard = self.specs.write();
        for (idx, row) in arr.iter().enumerate() {
            if row.get("status").and_then(|v| v.as_str()) != Some("TRADING") {
                continue;
            }
            let Some(symbol) = row.get("symbol").and_then(|v| v.as_str()) else {
                continue;
            };
            let tick = j_f64(row.get("tickSize"));
            let step = j_f64(row.get("sizeIncrement"));
            let min_notional = j_f64(row.get("minNotional")).max(5.0);
            let max_lev = j_f64(row.get("maxLeverage")).round().max(1.0) as u32;
            let pd = row
                .get("pricePrecision")
                .and_then(|v| v.as_u64())
                .unwrap_or(2) as u32;
            let sd = row
                .get("sizeDecimals")
                .and_then(|v| v.as_u64())
                .unwrap_or(8) as u32;
            if tick <= 0.0 || step <= 0.0 {
                continue;
            }
            let spec = InstrumentSpec {
                venue: VenueId::Bulk,
                symbol: symbol.to_string(),
                base_asset: symbol.trim_end_matches("-USD").to_string(),
                quote_asset: "USDC".into(),
                tick_size: tick,
                qty_step: step,
                price_decimals: pd,
                size_decimals: sd,
                min_qty: step,
                min_notional,
                max_leverage: max_lev,
                maker_fee_bps: 0.0,
                taker_fee_bps: 2.5,
                market_id: idx as i64,
            };
            guard.insert((VenueId::Bulk, symbol.to_string()), spec.clone());
            specs_out.push(spec);
        }
        Ok(specs_out)
    }

    async fn fetch_bbo(&self, symbol: &str) -> Result<MarketBbo> {
        // Use fresh WS cache if < 3s old
        if let Some(cached) = self.bbos.read().get(&(VenueId::Bulk, symbol.to_string())) {
            if now_ms() - cached.ts_ms < 3_000 && cached.is_valid() {
                return Ok(*cached);
            }
        }
        self.read_pacer.acquire().await;
        let ticker: Value = self
            .http
            .get(format!("{}/api/v1/ticker/{symbol}", self.rest_url))
            .send()
            .await?
            .json()
            .await?;
        let mark = j_f64(ticker.get("markPrice").or_else(|| ticker.get("lastPrice")));
        let bid = j_f64(ticker.get("bestBid").or_else(|| ticker.get("bid")));
        let ask = j_f64(ticker.get("bestAsk").or_else(|| ticker.get("ask")));
        let bbo = MarketBbo {
            bid: if bid > 0.0 { bid } else { mark },
            ask: if ask > 0.0 { ask } else { mark },
            mark,
            ts_ms: now_ms(),
        };
        if bbo.is_valid() {
            self.bbos
                .write()
                .insert((VenueId::Bulk, symbol.to_string()), bbo);
        }
        Ok(bbo)
    }

    async fn fetch_candles(
        &self,
        symbol: &str,
        interval: &str,
        limit: usize,
    ) -> Result<Vec<Candle>> {
        let bar_ms: i64 = match interval {
            "5m" => 5 * 60_000,
            "15m" => 15 * 60_000,
            "4h" => 4 * 3_600_000,
            "1d" => 86_400_000,
            _ => 3_600_000,
        };
        let end_ms = now_ms();
        let cap = limit.clamp(10, 1000);
        let start_ms = end_ms - (cap as i64) * bar_ms;
        let url = format!(
            "{}/api/v1/klines?symbol={symbol}&interval={interval}&startTime={start_ms}&endTime={end_ms}&limit={cap}",
            self.rest_url
        );
        let resp = self.http.get(&url).send().await?;
        if !resp.status().is_success() {
            return Err(anyhow!("bulk klines HTTP {}", resp.status()));
        }
        let data: Value = resp.json().await?;
        let mut out = Vec::new();
        if let Some(arr) = data.as_array() {
            for r in arr {
                let ts_ms = r.get("t").and_then(|v| v.as_i64()).unwrap_or(0);
                let o = j_f64(r.get("o"));
                let h = j_f64(r.get("h"));
                let l = j_f64(r.get("l"));
                let c = j_f64(r.get("c"));
                let v = j_f64(r.get("v"));
                if ts_ms > 0 && c > 0.0 {
                    out.push(Candle {
                        ts_ms,
                        open: o,
                        high: h,
                        low: l,
                        close: c,
                        volume: v,
                    });
                }
            }
        }
        out.sort_by_key(|c| c.ts_ms);
        Ok(out)
    }

    async fn fetch_market_tickers(&self) -> Result<Vec<MarketSnapshotMeta>> {
        // Query curated liquid Bulk markets gently so we never starve order/reconcile pacer
        let targets = [
            "BTC-USD",
            "ETH-USD",
            "SOL-USD",
            "HYPE-USD",
            "PAXG-USD",
            "XRP-USD",
            "ZEC-USD",
            "NEAR-USD",
        ];
        let mut out = Vec::new();
        let ts = now_ms();
        for sym in targets {
            let spec = self.specs.read().get(&(VenueId::Bulk, sym.to_string())).cloned();
            let Some(spec) = spec else { continue };
            let url = format!("{}/api/v1/ticker/{sym}", self.rest_url);
            if let Ok(resp) = self.http.get(&url).send().await {
                if let Ok(t) = resp.json::<Value>().await {
                    let mark = j_f64(t.get("markPrice").or_else(|| t.get("lastPrice")));
                    if mark > 0.0 {
                        let chg = j_f64(t.get("priceChangePercent"));
                        let vol = j_f64(t.get("quoteVolume"));
                        // Bulk fundingRate is hourly -> APR% = rate * 24 * 365 * 100
                        let funding_apr = j_f64(t.get("fundingRate")) * 24.0 * 365.0 * 100.0;
                        out.push(MarketSnapshotMeta {
                            venue: VenueId::Bulk,
                            symbol: sym.to_string(),
                            mark_price: mark,
                            change_24h_pct: chg,
                            volume_24h_usd: vol,
                            funding_apr_pct: funding_apr,
                            maker_fee_bps: spec.maker_fee_bps,
                            min_notional: spec.min_notional,
                            ts_ms: ts,
                        });
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Ok(out)
    }

    async fn fetch_account_snapshot(&self) -> Result<AccountSnapshot> {
        let full = self.fetch_full_account_raw().await?;
        let margin = full.get("margin").cloned().unwrap_or_else(|| json!({}));
        let wallet_balance = j_f64(margin.get("totalMargin"));
        let used = j_f64(margin.get("marginUsed"));

        let mut positions = HashMap::new();
        if let Some(arr) = full.get("positions").and_then(|v| v.as_array()) {
            for row in arr {
                if row.get("iso").and_then(|v| v.as_bool()).unwrap_or(false) {
                    continue;
                }
                let Some(sym) = row.get("symbol").and_then(|v| v.as_str()) else {
                    continue;
                };
                let qty = j_f64(row.get("size"));
                if qty.abs() < 1e-12 {
                    continue;
                }
                let entry = j_f64(
                    row.get("price")
                        .or_else(|| row.get("entryPrice"))
                        .or_else(|| row.get("avgEntryPrice")),
                );
                let mark = j_f64(
                    row.get("fairPrice")
                        .or_else(|| row.get("markPrice")),
                );
                let upnl = j_f64(row.get("unrealizedPnl"));
                let liq = row
                    .get("liquidationPrice")
                    .map(|v| j_f64(Some(v)))
                    .filter(|&p| p > 0.0);
                let lev = row
                    .get("leverage")
                    .map(|v| j_f64(Some(v)))
                    .filter(|&l| l > 0.0);
                positions.insert(
                    sym.to_string(),
                    PositionSnapshot {
                        symbol: sym.to_string(),
                        qty,
                        entry_price: entry,
                        mark_price: mark,
                        unrealized_pnl: upnl,
                        liquidation_price: liq,
                        leverage: lev,
                    },
                );
            }
        }
        // Bulk `totalMargin` is wallet cash balance excluding unrealized PnL
        // (verified: `transferableBalance == totalMargin + unrealizedPnl - bufferedMargin + executionImpact`).
        // True mark-to-market equity MUST include `unrealizedPnl`.
        let upnl_total = margin
            .get("unrealizedPnl")
            .map(|v| j_f64(Some(v)))
            .unwrap_or_else(|| positions.values().map(|p| p.unrealized_pnl).sum());
        let equity = (wallet_balance + upnl_total).max(0.0);
        let free = (equity - used).max(0.0);
        Ok(AccountSnapshot {
            venue: VenueId::Bulk,
            equity_usd: equity,
            free_margin_usd: free,
            margin_used_usd: used,
            positions,
            ts_ms: now_ms(),
        })
    }

    async fn fetch_open_orders(&self, symbol: Option<&str>) -> Result<Vec<ExchangeOrder>> {
        let full = self.fetch_full_account_raw().await?;
        let mut orders = parse_bulk_open_orders(&full);
        if let Some(sym) = symbol {
            orders.retain(|o| o.symbol == sym);
        }
        Ok(orders)
    }

    async fn fetch_funding_payments(
        &self,
        symbol: Option<&str>,
        since_ms: i64,
    ) -> Result<Vec<FundingEvent>> {
        let Some(owner) = self.owner.as_deref() else {
            return Ok(Vec::new());
        };
        let data = self
            .post_account(json!({
                "type": "fundingHistory",
                "user": owner,
                "limit": 100
            }))
            .await?;
        let mut out = Vec::new();
        let rows = data
            .get("data")
            .and_then(|v| v.as_array())
            .or_else(|| {
                data.as_array()
                    .and_then(|a| a.first())
                    .and_then(|o| o.get("fundingHistory"))
                    .and_then(|f| f.get("records").or_else(|| f.get("items")).or(Some(f)))
                    .and_then(|v| v.as_array())
            })
            .cloned()
            .unwrap_or_default();
        for row in rows {
            let sym = row
                .get("symbol")
                .and_then(|v| v.as_str())
                .unwrap_or_default();
            if let Some(target) = symbol {
                if sym != target {
                    continue;
                }
            }
            let ts_ns = row.get("timestamp").and_then(|v| v.as_i64()).unwrap_or(0);
            let ts_ms = if ts_ns > 1_000_000_000_000_000 {
                ts_ns / 1_000_000
            } else {
                ts_ns
            };
            if ts_ms < since_ms {
                continue;
            }
            let amt = j_f64(row.get("amount").or_else(|| row.get("payment")));
            let pid = format!("bulk:{sym}:{ts_ns}");
            out.push(FundingEvent {
                venue: VenueId::Bulk,
                symbol: sym.to_string(),
                payment_id: pid,
                amount_usd: amt,
                ts_ms,
            });
        }
        Ok(out)
    }

    async fn place_limit(&self, req: PlaceLimitReq) -> SubmitOutcome {
        let Some(signer) = self.signer.as_ref() else {
            return SubmitOutcome::err(req.client_order_id, "bulk signer not configured");
        };
        let tif = if req.is_ioc {
            BulkTif::Ioc
        } else {
            match req.policy {
                OrderPolicy::PostOnly => BulkTif::Alo,
                OrderPolicy::Gtc => BulkTif::Gtc,
            }
        };
        let nonce = signer.next_nonce();
        let signed = match signer.sign_limit_order(
            &req.symbol,
            req.side == Side::Buy,
            req.price,
            req.qty,
            tif,
            req.reduce_only,
            nonce,
        ) {
            Ok(s) => s,
            Err(e) => return SubmitOutcome::err(req.client_order_id, e.to_string()),
        };
        let oid = signed.order_id.clone().unwrap_or_default();
        match self.post_order_tx(&signed.body).await {
            Ok((429, _)) => SubmitOutcome::rate_limit(req.client_order_id, "bulk_429"),
            Ok((200, val)) => parse_bulk_submit_ack(&val, oid, req.client_order_id),
            Ok((code, val)) => {
                SubmitOutcome::err(req.client_order_id, format!("bulk HTTP {code}: {val}"))
            }
            Err(e) => SubmitOutcome::err(req.client_order_id, e.to_string()),
        }
    }

    async fn place_native_stop(&self, req: PlaceNativeStopReq) -> SubmitOutcome {
        let Some(signer) = self.signer.as_ref() else {
            return SubmitOutcome::err(req.client_order_id, "bulk signer not configured");
        };
        let nonce = signer.next_nonce();
        let signed = match signer.sign_native_stop(
            &req.symbol,
            req.side == Side::Buy,
            req.qty,
            req.trigger_price,
            nonce,
        ) {
            Ok(s) => s,
            Err(e) => return SubmitOutcome::err(req.client_order_id, e.to_string()),
        };
        let oid = signed.order_id.clone().unwrap_or_default();
        match self.post_order_tx(&signed.body).await {
            Ok((429, _)) => SubmitOutcome::rate_limit(req.client_order_id, "bulk_429"),
            Ok((200, val)) => parse_bulk_submit_ack(&val, oid, req.client_order_id),
            Ok((code, val)) => {
                SubmitOutcome::err(req.client_order_id, format!("bulk stop HTTP {code}: {val}"))
            }
            Err(e) => SubmitOutcome::err(req.client_order_id, e.to_string()),
        }
    }

    async fn cancel_order(
        &self,
        symbol: &str,
        order_id: &str,
        _client_order_id: Option<&str>,
    ) -> Result<()> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("bulk signer not configured"))?;
        let nonce = signer.next_nonce();
        let signed = signer.sign_cancel(symbol, order_id, nonce)?;
        let (status, val) = self.post_order_tx(&signed.body).await?;
        if status != 200 {
            return Err(anyhow!("bulk cancel HTTP {status}: {val}"));
        }
        Ok(())
    }

    async fn cancel_all(&self, symbol: Option<&str>) -> Result<()> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("bulk signer not configured"))?;
        let syms: Vec<String> = match symbol {
            Some(s) => vec![s.to_string()],
            None => self
                .fetch_open_orders(None)
                .await?
                .into_iter()
                .map(|o| o.symbol)
                .collect::<std::collections::HashSet<_>>()
                .into_iter()
                .collect(),
        };
        if syms.is_empty() {
            return Ok(());
        }
        let nonce = signer.next_nonce();
        let signed = signer.sign_cancel_all(&syms, nonce)?;
        let (status, val) = self.post_order_tx(&signed.body).await?;
        if status != 200 {
            return Err(anyhow!("bulk cancel_all HTTP {status}: {val}"));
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
                    let mut subs = Vec::new();
                    if let Some(owner) = self.owner.as_deref() {
                        subs.push(json!({"type": "account", "user": owner}));
                    }
                    for sym in &symbols {
                        subs.push(json!({"type": "ticker", "symbol": sym}));
                    }
                    if !subs.is_empty() {
                        let sub_msg = json!({"method": "subscribe", "subscription": subs});
                        if let Err(e) = write.send(Message::Text(sub_msg.to_string().into())).await {
                            warn!("[bulk] WS subscribe failed: {e}");
                            continue;
                        }
                    }
                    self.stream_ok.store(true, Ordering::Relaxed);
                    let _ = tx.send(VenueEvent::StreamUp(VenueId::Bulk)).await;
                    info!("[bulk] WS connected ({} topics)", subs.len());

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
                                            self.handle_ws_frame(&val, &tx).await;
                                        }
                                    }
                                    Some(Ok(Message::Ping(p))) => {
                                        let _ = write.send(Message::Pong(p)).await;
                                    }
                                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => {
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    self.stream_ok.store(false, Ordering::Relaxed);
                    let _ = tx
                        .send(VenueEvent::StreamDown {
                            venue: VenueId::Bulk,
                            reason: "ws_disconnected".into(),
                        })
                        .await;
                }
                Err(e) => {
                    warn!("[bulk] WS connect error: {e}; retrying in {:?}", backoff);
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
}

impl BulkVenue {
    async fn handle_ws_frame(&self, val: &Value, tx: &mpsc::Sender<VenueEvent>) {
        // Ticker updates: {"type":"ticker","data":{"ticker":{...}}} or {"channel":"ticker",...}
        let data = val.get("data").unwrap_or(val);
        if let Some(t) = data.get("ticker").or_else(|| {
            if val.get("type").and_then(|v| v.as_str()) == Some("ticker") {
                Some(data)
            } else {
                None
            }
        }) {
            if let Some(sym) = t.get("symbol").and_then(|v| v.as_str()) {
                let mark = j_f64(t.get("markPrice").or_else(|| t.get("lastPrice")));
                let bid = j_f64(t.get("bestBid").or_else(|| t.get("bid")));
                let ask = j_f64(t.get("bestAsk").or_else(|| t.get("ask")));
                let bbo = MarketBbo {
                    bid: if bid > 0.0 { bid } else { mark },
                    ask: if ask > 0.0 { ask } else { mark },
                    mark,
                    ts_ms: now_ms(),
                };
                if bbo.is_valid() {
                    self.bbos
                        .write()
                        .insert((VenueId::Bulk, sym.to_string()), bbo);
                    let _ = tx
                        .try_send(VenueEvent::BboUpdated {
                            venue: VenueId::Bulk,
                            symbol: sym.to_string(),
                            bbo,
                        });
                }
            }
        }

        // Account fills: check for tradeId + orderId
        let fills_arr = data
            .get("fills")
            .and_then(|v| v.as_array())
            .cloned()
            .or_else(|| {
                if data.get("tradeId").is_some() && data.get("orderId").is_some() {
                    Some(vec![data.clone()])
                } else {
                    None
                }
            });
        if let Some(fills) = fills_arr {
            for f in fills {
                if f.get("iso").and_then(|v| v.as_bool()).unwrap_or(false) {
                    continue;
                }
                let tid = f
                    .get("tradeId")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let oid = f
                    .get("orderId")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                let sym = f
                    .get("symbol")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string();
                if tid.is_empty() || oid.is_empty() || sym.is_empty() {
                    continue;
                }
                if !self.deduper.lock().insert_if_new(format!("bulk:{tid}")) {
                    continue;
                }
                let is_buy = f.get("isBuy").and_then(|v| v.as_bool()).unwrap_or(true);
                let qty = j_f64(f.get("size")).abs();
                let px = j_f64(f.get("price"));
                let fee = -j_f64(f.get("fee")); // Bulk WS fee is negative for expense
                let maker = f.get("maker").and_then(|v| v.as_bool()).unwrap_or(true);
                if qty <= 0.0 || px <= 0.0 {
                    continue;
                }
                let _ = tx
                    .send(VenueEvent::Fill(FillEvent {
                        venue: VenueId::Bulk,
                        symbol: sym,
                        fill_id: tid,
                        order_id: oid,
                        client_order_id: None,
                        side: if is_buy { Side::Buy } else { Side::Sell },
                        price: px,
                        qty,
                        fee_usd: fee,
                        is_maker: maker,
                        ts_ms: now_ms(),
                    }))
                    .await;
            }
        }
    }
}

fn parse_bulk_submit_ack(val: &Value, expected_oid: String, cloid: String) -> SubmitOutcome {
    if val.get("status").and_then(|v| v.as_str()) != Some("ok") {
        return SubmitOutcome::err(cloid, format!("bulk error ack: {val}"));
    }
    let Some(statuses) = val
        .get("response")
        .and_then(|r| r.get("data"))
        .and_then(|d| d.get("statuses"))
        .and_then(|s| s.as_array())
    else {
        return SubmitOutcome::ok(expected_oid, cloid);
    };
    for st in statuses {
        let Some(obj) = st.as_object() else {
            continue;
        };
        for (tag, body) in obj {
            let oid = body
                .get("oid")
                .and_then(|v| v.as_str())
                .unwrap_or(&expected_oid);
            if oid != expected_oid && statuses.len() > 1 {
                continue;
            }
            match tag.as_str() {
                "rejectedCrossing" => return SubmitOutcome::post_only_cross(cloid),
                "rejectedRiskLimit" | "rejectedInvalid" | "rejectedDuplicate" | "error" => {
                    return SubmitOutcome::err(cloid, format!("bulk {tag}: {body}"));
                }
                "filled" | "partiallyFilled" => {
                    let mut out = SubmitOutcome::ok(oid.to_string(), cloid);
                    out.filled_qty =
                        j_f64(body.get("filledSz").or_else(|| body.get("totalSz"))).abs();
                    let px = j_f64(body.get("avgPx").or_else(|| body.get("vwap")));
                    if px > 0.0 {
                        out.avg_px = Some(px);
                    }
                    return out;
                }
                _ => return SubmitOutcome::ok(oid.to_string(), cloid),
            }
        }
    }
    SubmitOutcome::ok(expected_oid, cloid)
}
