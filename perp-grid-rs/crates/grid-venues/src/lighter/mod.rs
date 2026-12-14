pub mod ffi;

use crate::traits::{
    FillDeduper, GridVenue, PlaceLimitReq, SharedBbos, SharedSpecs, SlidingPacer, SubmitOutcome,
    VenueEvent,
};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use ffi::{LighterFfiSigner, SignOrderParams};
use futures_util::{SinkExt, StreamExt};
use grid_core::{
    now_ms, AccountSnapshot, ExchangeOrder, FillEvent, InstrumentSpec, MarketBbo,
    MarketSnapshotMeta, OrderPolicy, PositionSnapshot, Side, VenueId,
};
use parking_lot::{Mutex, RwLock};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch, Mutex as AsyncMutex};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};

pub const LIGHTER_MAIN_REST: &str = "https://mainnet.zklighter.elliot.ai";
pub const LIGHTER_MAIN_WS: &str = "wss://mainnet.zklighter.elliot.ai/stream";
pub const LIGHTER_MAIN_CHAIN_ID: i32 = 304;

pub const LIGHTER_RH_REST: &str = "https://api.rh.lighter.xyz";
pub const LIGHTER_RH_WS: &str = "wss://api.rh.lighter.xyz/stream";
pub const LIGHTER_RH_CHAIN_ID: i32 = 466324;

const ORDER_TYPE_LIMIT: i32 = 0;
const TIF_IOC: i32 = 0;
const TIF_GTT: i32 = 1;
const TIF_POST_ONLY: i32 = 2;

pub struct LighterVenue {
    venue_id: VenueId,
    http: Client,
    rest_url: String,
    ws_url: String,
    account_index: Option<i64>,
    signer: Option<Arc<LighterFfiSigner>>,
    specs: SharedSpecs,
    bbos: SharedBbos,
    market_id_to_sym: Arc<RwLock<HashMap<i64, String>>>,
    nonce: AtomicI64,
    nonce_lock: AsyncMutex<()>,
    pacer: SlidingPacer,
    stream_ok: Arc<AtomicBool>,
    deduper: Arc<Mutex<FillDeduper>>,
}

impl LighterVenue {
    pub fn new(
        venue_id: VenueId,
        so_path: Option<&Path>,
        account_index: Option<i64>,
        api_key_index: Option<i32>,
        private_key_hex: Option<&str>,
        specs: SharedSpecs,
        bbos: SharedBbos,
    ) -> Result<Self> {
        let (rest_url, ws_url, chain_id) = match venue_id {
            VenueId::LighterRh => (
                LIGHTER_RH_REST.to_string(),
                LIGHTER_RH_WS.to_string(),
                LIGHTER_RH_CHAIN_ID,
            ),
            _ => (
                LIGHTER_MAIN_REST.to_string(),
                LIGHTER_MAIN_WS.to_string(),
                LIGHTER_MAIN_CHAIN_ID,
            ),
        };

        let signer = match (so_path, account_index, api_key_index, private_key_hex) {
            (Some(so), Some(acct), Some(kidx), Some(pk))
                if so.exists() && !pk.trim().is_empty() =>
            {
                Some(Arc::new(LighterFfiSigner::spawn(
                    so, &rest_url, pk, chain_id, kidx, acct,
                )?))
            }
            _ => None,
        };

        let http = Client::builder()
            .pool_idle_timeout(Duration::from_secs(60))
            .tcp_keepalive(Duration::from_secs(20))
            .timeout(Duration::from_secs(12))
            .user_agent("perp-grid-rs/0.1")
            .build()?;

        Ok(Self {
            venue_id,
            http,
            rest_url,
            ws_url,
            account_index,
            signer,
            specs,
            bbos,
            market_id_to_sym: Arc::new(RwLock::new(HashMap::new())),
            nonce: AtomicI64::new(-1),
            nonce_lock: AsyncMutex::new(()),
            // Lighter standard account ~40 rpm -> pace cleanly at 32/min
            pacer: SlidingPacer::new(32, Duration::from_secs(60), Duration::from_millis(250)),
            stream_ok: Arc::new(AtomicBool::new(false)),
            deduper: Arc::new(Mutex::new(FillDeduper::new(4096))),
        })
    }

    async fn alloc_nonce(&self) -> Result<i64> {
        let _g = self.nonce_lock.lock().await;
        let cur = self.nonce.load(Ordering::SeqCst);
        if cur >= 0 {
            self.nonce.store(cur + 1, Ordering::SeqCst);
            return Ok(cur);
        }
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("lighter signer not configured"))?;
        let url = format!(
            "{}/api/v1/nextNonce?account_index={}&api_key_index={}",
            self.rest_url, signer.account_index, signer.api_key_index
        );
        let val: Value = self.http.get(&url).send().await?.json().await?;
        let next = val
            .get("nonce")
            .and_then(|v| v.as_i64())
            .ok_or_else(|| anyhow!("lighter nextNonce missing: {val}"))?;
        self.nonce.store(next + 1, Ordering::SeqCst);
        Ok(next)
    }

    fn invalidate_nonce(&self) {
        self.nonce.store(-1, Ordering::SeqCst);
    }

    async fn send_tx(&self, tx_type: u8, tx_info: &str) -> Result<(u16, Value)> {
        self.pacer.acquire().await;
        let resp = self
            .http
            .post(format!("{}/api/v1/sendTx", self.rest_url))
            .form(&[
                ("tx_type", tx_type.to_string()),
                ("tx_info", tx_info.to_string()),
            ])
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status == 429 {
            self.pacer.note_cooldown(Duration::from_secs(15));
            return Ok((429, json!({"error": "rate_limited"})));
        }
        let val: Value = resp.json().await.unwrap_or_else(|_| json!({}));
        // Nonce error code 21104 -> invalidate local cache so next call refreshes
        let code = val.get("code").and_then(|v| v.as_i64()).unwrap_or(200);
        if code == 21104 {
            self.invalidate_nonce();
        }
        Ok((status, val))
    }

    fn get_spec(&self, symbol: &str) -> Result<InstrumentSpec> {
        self.specs
            .read()
            .get(&(self.venue_id, symbol.to_string()))
            .cloned()
            .ok_or_else(|| anyhow!("{} spec not loaded: {symbol}", self.venue_id))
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
impl GridVenue for LighterVenue {
    fn venue_id(&self) -> VenueId {
        self.venue_id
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
            .get(format!("{}/api/v1/orderBookDetails", self.rest_url))
            .send()
            .await?
            .json()
            .await?;
        let rows = val
            .get("order_book_details")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let mut specs_out = Vec::new();
        let mut s_guard = self.specs.write();
        let mut m_guard = self.market_id_to_sym.write();
        let mut b_guard = self.bbos.write();
        let ts = now_ms();

        for row in rows {
            if row.get("status").and_then(|v| v.as_str()) != Some("active") {
                continue;
            }
            if row.get("market_type").and_then(|v| v.as_str()) != Some("perp") {
                continue;
            }
            let Some(sym) = row.get("symbol").and_then(|v| v.as_str()) else {
                continue;
            };
            let mid = row.get("market_id").and_then(|v| v.as_i64()).unwrap_or(-1);
            if mid < 0 {
                continue;
            }
            let pd = row
                .get("supported_price_decimals")
                .and_then(|v| v.as_u64())
                .unwrap_or(2) as u32;
            let sd = row
                .get("supported_size_decimals")
                .and_then(|v| v.as_u64())
                .unwrap_or(4) as u32;
            let tick = 10f64.powi(-(pd as i32));
            let step = 10f64.powi(-(sd as i32));
            let min_qty = j_f64(row.get("min_base_amount")).max(step);
            let min_notional = j_f64(row.get("min_quote_amount")).max(5.0);
            let imf = j_f64(row.get("default_initial_margin_fraction"));
            let max_lev = if imf > 0.0 {
                (10_000.0 / imf).floor().clamp(1.0, 50.0) as u32
            } else {
                20
            };

            let spec = InstrumentSpec {
                venue: self.venue_id,
                symbol: sym.to_string(),
                base_asset: sym.to_string(),
                quote_asset: if self.venue_id == VenueId::LighterRh {
                    "USDG".into()
                } else {
                    "USDC".into()
                },
                tick_size: tick,
                qty_step: step,
                price_decimals: pd,
                size_decimals: sd,
                min_qty,
                min_notional,
                max_leverage: max_lev,
                maker_fee_bps: 0.0, // 0-fee standard account!
                taker_fee_bps: 0.0,
                market_id: mid,
            };
            s_guard.insert((self.venue_id, sym.to_string()), spec.clone());
            m_guard.insert(mid, sym.to_string());
            specs_out.push(spec);

            let last_px = j_f64(row.get("last_trade_price"));
            if last_px > 0.0 {
                b_guard.insert(
                    (self.venue_id, sym.to_string()),
                    MarketBbo {
                        bid: last_px,
                        ask: last_px,
                        mark: last_px,
                        ts_ms: ts,
                    },
                );
            }
        }
        Ok(specs_out)
    }

    async fn fetch_bbo(&self, symbol: &str) -> Result<MarketBbo> {
        if let Some(cached) = self
            .bbos
            .read()
            .get(&(self.venue_id, symbol.to_string()))
        {
            if now_ms() - cached.ts_ms < 3_000 && cached.is_valid() {
                return Ok(*cached);
            }
        }
        let spec = self.get_spec(symbol)?;
        let val: Value = self
            .http
            .get(format!(
                "{}/api/v1/orderBookOrders?market_id={}&limit=5",
                self.rest_url, spec.market_id
            ))
            .send()
            .await?
            .json()
            .await?;
        let bid = val
            .get("bids")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .map(|r| j_f64(r.get("price")))
            .unwrap_or(0.0);
        let ask = val
            .get("asks")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .map(|r| j_f64(r.get("price")))
            .unwrap_or(0.0);
        let mid = if bid > 0.0 && ask > 0.0 {
            (bid + ask) * 0.5
        } else {
            bid.max(ask)
        };
        let bbo = MarketBbo {
            bid,
            ask,
            mark: mid,
            ts_ms: now_ms(),
        };
        if bbo.is_valid() {
            self.bbos
                .write()
                .insert((self.venue_id, symbol.to_string()), bbo);
        }
        Ok(bbo)
    }

    async fn fetch_market_tickers(&self) -> Result<Vec<MarketSnapshotMeta>> {
        let resp = self
            .http
            .get(format!("{}/api/v1/funding-rates", self.rest_url))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Ok(Vec::new());
        }
        let val: Value = resp.json().await?;
        let Some(arr) = val.get("funding_rates").and_then(|v| v.as_array()) else {
            return Ok(Vec::new());
        };
        let specs = self.specs.read();
        let bbos = self.bbos.read();
        let ts = now_ms();
        let mut out = Vec::new();
        for r in arr {
            if r.get("exchange").and_then(|v| v.as_str()) != Some("lighter") {
                continue;
            }
            let Some(sym) = r.get("symbol").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(spec) = specs.get(&(self.venue_id, sym.to_string())) else {
                continue;
            };
            // Lighter funding rate is 8h rate -> APR% = rate * 3 * 365 * 100
            let funding_apr = j_f64(r.get("rate")) * 3.0 * 365.0 * 100.0;
            let mark = bbos
                .get(&(self.venue_id, sym.to_string()))
                .map(|b| b.reference_price())
                .unwrap_or(0.0);
            out.push(MarketSnapshotMeta {
                venue: self.venue_id,
                symbol: sym.to_string(),
                mark_price: mark,
                change_24h_pct: 0.0,
                volume_24h_usd: 20_000_000.0,
                funding_apr_pct: funding_apr,
                maker_fee_bps: spec.maker_fee_bps,
                min_notional: spec.min_notional,
                ts_ms: ts,
            });
        }
        Ok(out)
    }

    async fn fetch_account_snapshot(&self) -> Result<AccountSnapshot> {
        let acct_idx = self
            .account_index
            .ok_or_else(|| anyhow!("{} account_index not configured", self.venue_id))?;
        let val: Value = self
            .http
            .get(format!(
                "{}/api/v1/account?by=index&value={acct_idx}",
                self.rest_url
            ))
            .send()
            .await?
            .json()
            .await?;
        let acct = val
            .get("accounts")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .ok_or_else(|| anyhow!("lighter account missing: {val}"))?;
        let equity = j_f64(acct.get("total_asset_value").or_else(|| acct.get("collateral")));
        let free = j_f64(acct.get("available_balance"));
        let used = (equity - free).max(0.0);

        let mut positions = HashMap::new();
        if let Some(arr) = acct.get("positions").and_then(|v| v.as_array()) {
            for p in arr {
                let raw_qty = j_f64(p.get("position"));
                if raw_qty.abs() < 1e-12 {
                    continue;
                }
                let sign = p.get("sign").and_then(|v| v.as_i64()).unwrap_or(1);
                let qty = if sign < 0 {
                    -raw_qty.abs()
                } else {
                    raw_qty.abs()
                };
                let sym = p
                    .get("symbol")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| {
                        let mid = p.get("market_id").and_then(|v| v.as_i64())?;
                        self.market_id_to_sym.read().get(&mid).cloned()
                    })
                    .unwrap_or_default();
                if sym.is_empty() {
                    continue;
                }
                let entry = j_f64(p.get("avg_entry_price"));
                let pos_val = j_f64(p.get("position_value"));
                let mark = if qty.abs() > 0.0 && pos_val > 0.0 {
                    pos_val / qty.abs()
                } else {
                    entry
                };
                let upnl = j_f64(p.get("unrealized_pnl"));
                let liq = p
                    .get("liquidation_price")
                    .map(|v| j_f64(Some(v)))
                    .filter(|&x| x > 0.0);
                positions.insert(
                    sym.clone(),
                    PositionSnapshot {
                        symbol: sym,
                        qty,
                        entry_price: entry,
                        mark_price: mark,
                        unrealized_pnl: upnl,
                        liquidation_price: liq,
                        leverage: None,
                    },
                );
            }
        }
        Ok(AccountSnapshot {
            venue: self.venue_id,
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
            .ok_or_else(|| anyhow!("{} signer required for active orders", self.venue_id))?;
        let auth = signer.create_auth_token(300).await?;
        let market_ids: Vec<(i64, String)> = match symbol {
            Some(sym) => {
                let spec = self.get_spec(sym)?;
                vec![(spec.market_id, sym.to_string())]
            }
            None => self
                .market_id_to_sym
                .read()
                .iter()
                .map(|(&id, s)| (id, s.clone()))
                .collect(),
        };

        let mut out = Vec::new();
        for (mid, sym) in market_ids {
            let val: Value = self
                .http
                .get(format!(
                    "{}/api/v1/accountActiveOrders?account_index={}&market_id={}&auth={}",
                    self.rest_url, signer.account_index, mid, auth
                ))
                .send()
                .await?
                .json()
                .await?;
            if let Some(arr) = val.get("orders").and_then(|v| v.as_array()) {
                for o in arr {
                    let oid = o
                        .get("order_index")
                        .or_else(|| o.get("order_id"))
                        .and_then(|v| {
                            v.as_i64()
                                .map(|n| n.to_string())
                                .or_else(|| v.as_str().map(|s| s.to_string()))
                        })
                        .unwrap_or_default();
                    let cloid = o
                        .get("client_order_index")
                        .and_then(|v| v.as_i64())
                        .map(|n| n.to_string());
                    let is_ask = o.get("is_ask").and_then(|v| v.as_bool()).unwrap_or(false);
                    let px = j_f64(o.get("price"));
                    let orig = j_f64(o.get("initial_base_amount")).abs();
                    let filled = j_f64(o.get("filled_base_amount")).abs();
                    let reduce_only = o
                        .get("reduce_only")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if oid.is_empty() {
                        continue;
                    }
                    out.push(ExchangeOrder {
                        venue: self.venue_id,
                        symbol: sym.clone(),
                        order_id: oid,
                        client_order_id: cloid,
                        side: if is_ask { Side::Sell } else { Side::Buy },
                        price: px,
                        qty: orig,
                        filled_qty: filled,
                        reduce_only,
                        is_stop: false,
                        trigger_price: None,
                        status: o
                            .get("status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("open")
                            .to_string(),
                        ts_ms: now_ms(),
                    });
                }
            }
        }
        Ok(out)
    }

    async fn place_limit(&self, req: PlaceLimitReq) -> SubmitOutcome {
        let Some(signer) = self.signer.as_ref() else {
            return SubmitOutcome::err(req.client_order_id, "lighter signer not configured");
        };
        let spec = match self.get_spec(&req.symbol) {
            Ok(s) => s,
            Err(e) => return SubmitOutcome::err(req.client_order_id, e.to_string()),
        };
        let nonce = match self.alloc_nonce().await {
            Ok(n) => n,
            Err(e) => return SubmitOutcome::err(req.client_order_id, e.to_string()),
        };
        let base_units = (req.qty * 10f64.powi(spec.size_decimals as i32)).round() as i64;
        let price_units = (req.price * 10f64.powi(spec.price_decimals as i32)).round() as i32;
        if base_units <= 0 || price_units <= 0 {
            return SubmitOutcome::err(req.client_order_id, "lighter quantized qty/price <= 0");
        }
        let coi = req
            .client_order_id
            .parse::<i64>()
            .unwrap_or_else(|_| (now_ms() & 0xFFFF_FFFF).max(1));
        let (tif, expiry) = if req.is_ioc {
            (TIF_IOC, 0)
        } else {
            let exp = now_ms() + 27 * 86_400_000;
            match req.policy {
                OrderPolicy::PostOnly => (TIF_POST_ONLY, exp),
                OrderPolicy::Gtc => (TIF_GTT, exp),
            }
        };
        let signed = match signer
            .sign_create_order(SignOrderParams {
                market_index: spec.market_id,
                client_order_index: coi,
                base_amount: base_units,
                price: price_units,
                is_ask: req.side == Side::Sell,
                order_type: ORDER_TYPE_LIMIT,
                time_in_force: tif,
                reduce_only: req.reduce_only,
                order_expiry: expiry,
                nonce,
            })
            .await
        {
            Ok(s) => s,
            Err(e) => return SubmitOutcome::err(req.client_order_id, e.to_string()),
        };
        match self.send_tx(signed.tx_type, &signed.tx_info).await {
            Ok((429, _)) => SubmitOutcome::rate_limit(req.client_order_id, "lighter_429"),
            Ok((200, val)) => {
                let code = val.get("code").and_then(|v| v.as_i64()).unwrap_or(200);
                if code == 200 {
                    SubmitOutcome::ok(signed.tx_hash, req.client_order_id)
                } else {
                    let msg = val
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("lighter tx rejected");
                    if msg.to_ascii_lowercase().contains("post") {
                        SubmitOutcome::post_only_cross(req.client_order_id)
                    } else {
                        SubmitOutcome::err(req.client_order_id, format!("code={code}: {msg}"))
                    }
                }
            }
            Ok((st, val)) => {
                SubmitOutcome::err(req.client_order_id, format!("lighter HTTP {st}: {val}"))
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
            .ok_or_else(|| anyhow!("lighter signer not configured"))?;
        let spec = self.get_spec(symbol)?;
        let order_index = order_id
            .parse::<i64>()
            .map_err(|_| anyhow!("lighter cancel requires numeric order_index, got {order_id}"))?;
        let nonce = self.alloc_nonce().await?;
        let signed = signer
            .sign_cancel_order(spec.market_id, order_index, nonce)
            .await?;
        let (st, val) = self.send_tx(signed.tx_type, &signed.tx_info).await?;
        if st != 200 {
            return Err(anyhow!("lighter cancel HTTP {st}: {val}"));
        }
        Ok(())
    }

    async fn cancel_all(&self, symbol: Option<&str>) -> Result<()> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("lighter signer not configured"))?;
        let mid = match symbol {
            Some(s) => self.get_spec(s)?.market_id,
            None => 0,
        };
        let nonce = self.alloc_nonce().await?;
        let signed = signer.sign_cancel_all(mid, nonce).await?;
        let (st, val) = self.send_tx(signed.tx_type, &signed.tx_info).await?;
        if st != 200 {
            return Err(anyhow!("lighter cancel_all HTTP {st}: {val}"));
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
                    for sym in &symbols {
                        if let Ok(spec) = self.get_spec(sym) {
                            let sub = json!({"type": "subscribe", "channel": format!("order_book/{}", spec.market_id)});
                            let _ = write.send(Message::Text(sub.to_string().into())).await;
                        }
                    }
                    if let (Some(signer), Some(acct_idx)) = (self.signer.as_ref(), self.account_index)
                    {
                        if let Ok(tok) = signer.create_auth_token(3600).await {
                            for sym in &symbols {
                                if let Ok(spec) = self.get_spec(sym) {
                                    let sub = json!({
                                        "type": "subscribe",
                                        "channel": format!("account_orders/{}/{}", spec.market_id, acct_idx),
                                        "auth": tok,
                                    });
                                    let _ = write.send(Message::Text(sub.to_string().into())).await;
                                }
                            }
                        }
                    }
                    self.stream_ok.store(true, Ordering::Relaxed);
                    let _ = tx.send(VenueEvent::StreamUp(self.venue_id)).await;
                    info!("[{}] WS connected ({} symbols)", self.venue_id, symbols.len());

                    let mut ping = tokio::time::interval(Duration::from_secs(20));
                    let mut auth_rotate = tokio::time::interval(Duration::from_secs(50 * 60));
                    ping.tick().await;
                    auth_rotate.tick().await;
                    loop {
                        tokio::select! {
                            _ = shutdown.changed() => {
                                if *shutdown.borrow() {
                                    self.stream_ok.store(false, Ordering::Relaxed);
                                    return;
                                }
                            }
                            _ = auth_rotate.tick() => {
                                // Clean reconnect every 50 min to rotate 60-min auth token
                                break;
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
                                            if val.get("type").and_then(|v| v.as_str()) == Some("ping") {
                                                let _ = write.send(Message::Text(json!({"type": "pong"}).to_string().into())).await;
                                                continue;
                                            }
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
                            venue: self.venue_id,
                            reason: "ws_disconnected".into(),
                        })
                        .await;
                }
                Err(e) => {
                    warn!("[{}] WS connect error: {e}; retrying in {:?}", self.venue_id, backoff);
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

impl LighterVenue {
    async fn handle_ws_msg(&self, val: &Value, tx: &mpsc::Sender<VenueEvent>) {
        let channel = val.get("channel").and_then(|v| v.as_str()).unwrap_or("");
        if channel.starts_with("order_book:") || channel.starts_with("order_book/") {
            let mid_str = channel.split([':', '/']).nth(1).unwrap_or("");
            if let Ok(mid) = mid_str.parse::<i64>() {
                let sym = self.market_id_to_sym.read().get(&mid).cloned();
                if let (Some(sym), Some(ob)) = (sym, val.get("order_book")) {
                    let bid = ob
                        .get("bids")
                        .and_then(|v| v.as_array())
                        .and_then(|a| a.first())
                        .map(|r| j_f64(r.get("price")))
                        .unwrap_or(0.0);
                    let ask = ob
                        .get("asks")
                        .and_then(|v| v.as_array())
                        .and_then(|a| a.first())
                        .map(|r| j_f64(r.get("price")))
                        .unwrap_or(0.0);
                    if bid > 0.0 || ask > 0.0 {
                        let prev = self.bbos.read().get(&(self.venue_id, sym.clone())).copied().unwrap_or_default();
                        let b = if bid > 0.0 { bid } else { prev.bid };
                        let a = if ask > 0.0 { ask } else { prev.ask };
                        let mid_px = if b > 0.0 && a > 0.0 { (b + a) * 0.5 } else { b.max(a) };
                        let bbo = MarketBbo { bid: b, ask: a, mark: mid_px, ts_ms: now_ms() };
                        self.bbos.write().insert((self.venue_id, sym.clone()), bbo);
                        let _ = tx.try_send(VenueEvent::BboUpdated {
                            venue: self.venue_id,
                            symbol: sym,
                            bbo,
                        });
                    }
                }
            }
        } else if channel.starts_with("account_orders:") || channel.starts_with("account_orders/") {
            if let Some(orders_map) = val.get("orders").and_then(|v| v.as_object()) {
                for (mid_str, arr_val) in orders_map {
                    let Ok(mid) = mid_str.parse::<i64>() else {
                        continue;
                    };
                    let Some(sym) = self.market_id_to_sym.read().get(&mid).cloned() else {
                        continue;
                    };
                    let Some(arr) = arr_val.as_array() else {
                        continue;
                    };
                    for o in arr {
                        let status = o.get("status").and_then(|v| v.as_str()).unwrap_or("");
                        let oid = o
                            .get("order_index")
                            .and_then(|v| v.as_i64())
                            .map(|n| n.to_string())
                            .unwrap_or_default();
                        let cloid = o
                            .get("client_order_index")
                            .and_then(|v| v.as_i64())
                            .map(|n| n.to_string());
                        let filled = j_f64(o.get("filled_base_amount")).abs();
                        if status == "filled" && filled > 0.0 {
                            let key = format!("lt:{}:{oid}:{filled:.8}", self.venue_id);
                            if self.deduper.lock().insert_if_new(key.clone()) {
                                let is_ask = o.get("is_ask").and_then(|v| v.as_bool()).unwrap_or(false);
                                let px = j_f64(o.get("price"));
                                let _ = tx
                                    .send(VenueEvent::Fill(FillEvent {
                                        venue: self.venue_id,
                                        symbol: sym.clone(),
                                        fill_id: key,
                                        order_id: oid.clone(),
                                        client_order_id: cloid.clone(),
                                        side: if is_ask { Side::Sell } else { Side::Buy },
                                        price: px,
                                        qty: filled,
                                        fee_usd: 0.0,
                                        is_maker: true,
                                        ts_ms: now_ms(),
                                    }))
                                    .await;
                            }
                        }
                        if matches!(status, "filled" | "canceled" | "cancelled" | "expired") {
                            let _ = tx
                                .send(VenueEvent::OrderClosed {
                                    venue: self.venue_id,
                                    symbol: sym.clone(),
                                    order_id: oid,
                                    client_order_id: cloid,
                                    status: status.to_string(),
                                })
                                .await;
                        }
                    }
                }
            }
        }
    }
}
