pub mod ffi;

use crate::traits::{
    PacerStats, PlaceLimitReq, SharedBbos, SharedSpecs, SlidingPacer, SubmitOutcome, VenueEvent,
    VolVenue,
};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use ffi::{LighterFfiSigner, SignOrderParams};
use futures_util::{SinkExt, StreamExt};
use parking_lot::{Mutex, RwLock};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch, Mutex as AsyncMutex};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};
use vol_core::{
    canonical_symbol, now_ms, AccountSnapshot, ExchangeOrder, FillEvent, InstrumentSpec, MarketBbo,
    OrderPolicy, PositionSnapshot, Side, VenueId,
};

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
    /// When sharing the same Lighter API key index with perp-arb-rs / perp-grid-rs,
    /// always fetch fresh nextNonce before signing and retry once on code 21104.
    shared_api_key: bool,
    specs: SharedSpecs,
    bbos: SharedBbos,
    market_id_to_sym: Arc<RwLock<HashMap<i64, String>>>,
    /// Map client_order_index -> exchange order_index for reliable cancel_order during M2 chase
    cloid_to_order_index: Arc<RwLock<HashMap<String, i64>>>,
    /// Cumulative filled_base_amount tracked per order_index to emit exact incremental fills
    order_filled_qty: Arc<Mutex<HashMap<i64, f64>>>,
    nonce: AtomicI64,
    nonce_lock: AsyncMutex<()>,
    pacer: SlidingPacer,
    stream_ok: Arc<AtomicBool>,
    /// Account-tier fees fetched from `/api/v1/accountLimits` (`current_maker_fee_tick` / `current_taker_fee_tick` / 100.0).
    /// Standard accounts = (0.0, 0.0); Advanced accounts = (0.40, 2.80) bp.
    account_fee_bps: Arc<RwLock<(f64, f64)>>,
}

impl LighterVenue {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        venue_id: VenueId,
        so_path: Option<&Path>,
        account_index: Option<i64>,
        api_key_index: Option<i32>,
        private_key_hex: Option<&str>,
        shared_api_key: bool,
        max_rpm: usize,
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
            .user_agent("perp-vol-rs/0.1")
            .build()?;

        let rpm = max_rpm.clamp(4, 38);
        let min_spacing = if shared_api_key {
            Duration::from_millis(800)
        } else {
            Duration::from_millis(200)
        };

        Ok(Self {
            venue_id,
            http,
            rest_url,
            ws_url,
            account_index,
            signer,
            shared_api_key,
            specs,
            bbos,
            market_id_to_sym: Arc::new(RwLock::new(HashMap::new())),
            cloid_to_order_index: Arc::new(RwLock::new(HashMap::new())),
            order_filled_qty: Arc::new(Mutex::new(HashMap::new())),
            nonce: AtomicI64::new(-1),
            nonce_lock: AsyncMutex::new(()),
            pacer: SlidingPacer::new(rpm, Duration::from_secs(60), min_spacing),
            stream_ok: Arc::new(AtomicBool::new(false)),
            account_fee_bps: Arc::new(RwLock::new((0.0, 0.0))),
        })
    }

    async fn fetch_account_fee_bps(&self) -> Option<(f64, f64)> {
        let signer = self.signer.as_ref()?;
        let auth = match signer.create_auth_token(300).await {
            Ok(t) => t,
            Err(e) => {
                warn!("[{}] accountLimits auth token failed: {e}", self.venue_id);
                return None;
            }
        };
        let url = format!(
            "{}/api/v1/accountLimits?account_index={}",
            self.rest_url, signer.account_index
        );
        let resp = match self
            .http
            .get(&url)
            .header("Authorization", auth)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                warn!("[{}] accountLimits request failed: {e}", self.venue_id);
                return None;
            }
        };
        if !resp.status().is_success() {
            warn!(
                "[{}] accountLimits HTTP {} — keeping cached fee tier",
                self.venue_id,
                resp.status()
            );
            return None;
        }
        let val: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                warn!("[{}] accountLimits JSON parse failed: {e}", self.venue_id);
                return None;
            }
        };
        let (maker_bps, taker_bps, tier) = parse_account_fee_bps(&val)?;
        *self.account_fee_bps.write() = (maker_bps, taker_bps);
        info!(
            "[{}] account fee tier={} maker={:.2}bp taker={:.2}bp",
            self.venue_id, tier, maker_bps, taker_bps
        );
        Some((maker_bps, taker_bps))
    }

    async fn alloc_nonce(&self, force_fresh: bool) -> Result<i64> {
        let _g = self.nonce_lock.lock().await;
        if !self.shared_api_key && !force_fresh {
            let cur = self.nonce.load(Ordering::SeqCst);
            if cur >= 0 {
                self.nonce.store(cur + 1, Ordering::SeqCst);
                return Ok(cur);
            }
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
        let code = val.get("code").and_then(|v| v.as_i64()).unwrap_or(200);
        if code == 21104 {
            self.invalidate_nonce();
        }
        Ok((status, val))
    }

    fn get_spec(&self, sym: &str) -> Result<InstrumentSpec> {
        let c = canonical_symbol(sym);
        self.specs
            .read()
            .get(&(self.venue_id, c.clone()))
            .cloned()
            .ok_or_else(|| anyhow!("{} spec not loaded: {c}", self.venue_id))
    }

    async fn refresh_funding_rates(&self) {
        if let Ok(resp) = self
            .http
            .get(format!("{}/api/v1/funding-rates", self.rest_url))
            .send()
            .await
        {
            if let Ok(val) = resp.json::<Value>().await {
                if let Some(arr) = val.get("funding_rates").and_then(|v| v.as_array()) {
                    let mut bbos = self.bbos.write();
                    for r in arr {
                        if r.get("exchange").and_then(|v| v.as_str()) != Some("lighter") {
                            continue;
                        }
                        let Some(raw_sym) = r.get("symbol").and_then(|v| v.as_str()) else {
                            continue;
                        };
                        let canon = canonical_symbol(raw_sym);
                        // Lighter reports 8h funding rate -> convert to hourly
                        let hourly = j_f64(r.get("rate")) / 8.0;
                        if let Some(b) = bbos.get_mut(&(self.venue_id, canon)) {
                            b.funding_rate_hourly = hourly;
                        }
                    }
                }
            }
        }
    }
}

fn j_f64(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

/// Parse Lighter `/api/v1/accountLimits` account-tier fee ticks into basis points.
/// Lighter encodes fee ticks in 1e-6 units (`0.01 bp` per tick): e.g. 40 -> 0.40 bp, 280 -> 2.80 bp.
fn parse_account_fee_bps(val: &Value) -> Option<(f64, f64, String)> {
    let m_tick = val.get("current_maker_fee_tick")?;
    let t_tick = val.get("current_taker_fee_tick")?;
    let maker_bps = (j_f64(Some(m_tick)) / 100.0).max(0.0);
    let taker_bps = (j_f64(Some(t_tick)) / 100.0).max(0.0);
    if !maker_bps.is_finite() || !taker_bps.is_finite() {
        return None;
    }
    let tier = val
        .get("user_tier_name")
        .or_else(|| val.get("user_tier"))
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    Some((maker_bps, taker_bps, tier))
}

#[async_trait]
impl VolVenue for LighterVenue {
    fn venue_id(&self) -> VenueId {
        self.venue_id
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
        let (acct_maker_bps, acct_taker_bps) = self
            .fetch_account_fee_bps()
            .await
            .unwrap_or_else(|| *self.account_fee_bps.read());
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
        {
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
                let Some(native) = row.get("symbol").and_then(|v| v.as_str()) else {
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
                let min_notional = j_f64(row.get("min_quote_amount")).max(10.0);
                let imf = j_f64(row.get("default_initial_margin_fraction"));
                let max_lev = if imf > 0.0 {
                    (10_000.0 / imf).floor().clamp(1.0, 50.0)
                } else {
                    20.0
                };
                let canon = canonical_symbol(native);
                let market_maker_bps = (j_f64(row.get("maker_fee")) * 1e4).max(0.0);
                let market_taker_bps = (j_f64(row.get("taker_fee")) * 1e4).max(0.0);
                let spec = InstrumentSpec {
                    venue: self.venue_id,
                    symbol: canon.clone(),
                    venue_symbol: native.to_string(),
                    market_id: mid,
                    tick_size: tick,
                    qty_step: step,
                    price_decimals: pd,
                    size_decimals: sd,
                    min_qty,
                    min_notional,
                    max_leverage: max_lev,
                    maker_fee_bps: market_maker_bps.max(acct_maker_bps),
                    taker_fee_bps: market_taker_bps.max(acct_taker_bps),
                };
                s_guard.insert((self.venue_id, canon.clone()), spec.clone());
                m_guard.insert(mid, canon.clone());
                specs_out.push(spec);

                let last_px = j_f64(row.get("last_trade_price"));
                if last_px > 0.0 {
                    b_guard.insert(
                        (self.venue_id, canon),
                        MarketBbo {
                            bid: last_px,
                            ask: last_px,
                            bid_size: 0.0,
                            ask_size: 0.0,
                            mark: last_px,
                            funding_rate_hourly: 0.0,
                            ts_ms: ts,
                        },
                    );
                }
            }
        }
        self.refresh_funding_rates().await;
        Ok(specs_out)
    }

    async fn fetch_bbo(&self, sym: &str) -> Result<MarketBbo> {
        let canon = canonical_symbol(sym);
        if let Some(cached) = self.bbos.read().get(&(self.venue_id, canon.clone())) {
            if now_ms() - cached.ts_ms < 2_500 && cached.is_valid() {
                return Ok(*cached);
            }
        }
        let spec = self.get_spec(&canon)?;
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
        let prev_funding = self
            .bbos
            .read()
            .get(&(self.venue_id, canon.clone()))
            .map(|b| b.funding_rate_hourly)
            .unwrap_or(0.0);
        let bbo = MarketBbo {
            bid,
            ask,
            bid_size: 0.0,
            ask_size: 0.0,
            mark: mid,
            funding_rate_hourly: prev_funding,
            ts_ms: now_ms(),
        };
        if bbo.is_valid() {
            self.bbos.write().insert((self.venue_id, canon), bbo);
        }
        Ok(bbo)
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

        let mut positions = Vec::new();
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
                    .map(canonical_symbol)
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
                positions.push(PositionSnapshot {
                    venue: self.venue_id,
                    symbol: sym,
                    qty,
                    entry_price: entry,
                    mark_price: mark,
                    unrealized_pnl: j_f64(p.get("unrealized_pnl")),
                    liq_price: p
                        .get("liquidation_price")
                        .map(|v| j_f64(Some(v)))
                        .filter(|&x| x > 0.0),
                    leverage: 10.0,
                });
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

    async fn fetch_open_orders(&self, sym_filter: Option<&str>) -> Result<Vec<ExchangeOrder>> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("{} signer required for active orders", self.venue_id))?;
        let auth = signer.create_auth_token(300).await?;
        let market_ids: Vec<(i64, String)> = match sym_filter {
            Some(sym) => {
                let spec = self.get_spec(sym)?;
                vec![(spec.market_id, spec.symbol)]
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
                    let oid_i64 = o
                        .get("order_index")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(-1);
                    let oid = if oid_i64 >= 0 {
                        oid_i64.to_string()
                    } else {
                        o.get("order_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or_default()
                            .to_string()
                    };
                    let cloid = o
                        .get("client_order_index")
                        .and_then(|v| v.as_i64())
                        .map(|n| n.to_string());
                    if oid_i64 >= 0 {
                        if let Some(ref c) = cloid {
                            self.cloid_to_order_index.write().insert(c.clone(), oid_i64);
                        }
                    }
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
        let base_units = (req.qty * 10f64.powi(spec.size_decimals as i32)).round() as i64;
        let price_units = (req.price * 10f64.powi(spec.price_decimals as i32)).round() as i32;
        if base_units <= 0 || price_units <= 0 {
            return SubmitOutcome::err(req.client_order_id, "lighter quantized qty/price <= 0");
        }
        // Derive deterministic positive numeric client_order_index in [1, 2^48-1]
        let coi = req
            .client_order_id
            .parse::<i64>()
            .unwrap_or_else(|_| {
                let mut h: u64 = 14695981039346656037;
                for b in req.client_order_id.as_bytes() {
                    h ^= *b as u64;
                    h = h.wrapping_mul(1099511628211);
                }
                ((h & 0x0000_FFFF_FFFF_FFFF) as i64).max(1)
            });
        let coi_str = coi.to_string();
        let (tif, expiry) = match req.policy {
            OrderPolicy::Ioc => (TIF_IOC, 0),
            OrderPolicy::PostOnly => (TIF_POST_ONLY, now_ms() + 27 * 86_400_000),
            OrderPolicy::Gtc => (TIF_GTT, now_ms() + 27 * 86_400_000),
        };

        for attempt in 0..2 {
            let nonce = match self.alloc_nonce(attempt > 0).await {
                Ok(n) => n,
                Err(e) => return SubmitOutcome::err(coi_str, e.to_string()),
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
                Err(e) => return SubmitOutcome::err(coi_str, e.to_string()),
            };
            match self.send_tx(signed.tx_type, &signed.tx_info).await {
                Ok((429, _)) => return SubmitOutcome::rate_limit(coi_str, "lighter_429"),
                Ok((200, val)) => {
                    let code = val.get("code").and_then(|v| v.as_i64()).unwrap_or(200);
                    if code == 21104 && attempt == 0 {
                        // Stale nonce due to shared API key with perp-arb-rs -> retry once with fresh nonce
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                    if code == 200 {
                        return SubmitOutcome::ok(signed.tx_hash, coi_str);
                    }
                    let msg = val
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("lighter tx rejected");
                    if msg.to_ascii_lowercase().contains("post") {
                        return SubmitOutcome::post_only_cross(coi_str);
                    }
                    return SubmitOutcome::err(coi_str, format!("code={code}: {msg}"));
                }
                Ok((st, val)) => {
                    return SubmitOutcome::err(coi_str, format!("lighter HTTP {st}: {val}"));
                }
                Err(e) => return SubmitOutcome::err(coi_str, e.to_string()),
            }
        }
        SubmitOutcome::err(coi_str, "lighter nonce retry exhausted")
    }

    async fn cancel_order(
        &self,
        sym: &str,
        order_id: &str,
        client_order_id: Option<&str>,
    ) -> Result<()> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("lighter signer not configured"))?;
        let spec = self.get_spec(sym)?;

        // Resolve numeric order_index either directly, from WS cloid map, or via REST lookup
        let mut order_index = order_id.parse::<i64>().ok().or_else(|| {
            client_order_id
                .and_then(|c| self.cloid_to_order_index.read().get(c).copied())
        });
        if order_index.is_none() {
            if let Ok(open) = self.fetch_open_orders(Some(sym)).await {
                for o in open {
                    if o.order_id == order_id
                        || (client_order_id.is_some() && o.client_order_id.as_deref() == client_order_id)
                    {
                        order_index = o.order_id.parse::<i64>().ok();
                        break;
                    }
                }
            }
        }
        let Some(oidx) = order_index else {
            // Order is no longer active on Lighter (already filled or expired)
            return Ok(());
        };

        for attempt in 0..2 {
            let nonce = self.alloc_nonce(attempt > 0).await?;
            let signed = signer
                .sign_cancel_order(spec.market_id, oidx, nonce)
                .await?;
            let (st, val) = self.send_tx(signed.tx_type, &signed.tx_info).await?;
            let code = val.get("code").and_then(|v| v.as_i64()).unwrap_or(200);
            if code == 21104 && attempt == 0 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            if st != 200 {
                return Err(anyhow!("lighter cancel HTTP {st}: {val}"));
            }
            return Ok(());
        }
        Ok(())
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
            match tokio_tungstenite::connect_async(&self.ws_url).await {
                Ok((ws, _)) => {
                    backoff = Duration::from_secs(1);
                    let (mut write, mut read) = ws.split();
                    let mut books: HashMap<String, (BTreeMap<i64, f64>, BTreeMap<i64, f64>, f64)> =
                        HashMap::new();
                    for sym in &canonical_symbols {
                        if let Ok(spec) = self.get_spec(sym) {
                            let sub = json!({"type": "subscribe", "channel": format!("order_book/{}", spec.market_id)});
                            let _ = write.send(Message::Text(sub.to_string().into())).await;
                        }
                    }
                    if let (Some(signer), Some(acct_idx)) = (self.signer.as_ref(), self.account_index)
                    {
                        if let Ok(tok) = signer.create_auth_token(3600).await {
                            for sym in &canonical_symbols {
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
                    info!(
                        "[{}] WS connected ({} symbols)",
                        self.venue_id,
                        canonical_symbols.len()
                    );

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
                            _ = auth_rotate.tick() => break,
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
                            venue: self.venue_id,
                            reason: "ws_disconnected".into(),
                        })
                        .await;
                }
                Err(e) => {
                    warn!(
                        "[{}] WS connect error: {e}; retrying in {:?}",
                        self.venue_id, backoff
                    );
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
    async fn handle_ws_msg(
        &self,
        val: &Value,
        books: &mut HashMap<String, (BTreeMap<i64, f64>, BTreeMap<i64, f64>, f64)>,
        tx: &mpsc::Sender<VenueEvent>,
    ) {
        let msg_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let channel = val.get("channel").and_then(|v| v.as_str()).unwrap_or("");
        if channel.starts_with("order_book:") || channel.starts_with("order_book/") {
            let mid_str = channel.split([':', '/']).nth(1).unwrap_or("");
            if let Ok(mid) = mid_str.parse::<i64>() {
                let sym = self.market_id_to_sym.read().get(&mid).cloned();
                if let (Some(sym), Some(ob)) = (sym, val.get("order_book")) {
                    let tick = self
                        .specs
                        .read()
                        .get(&(self.venue_id, sym.clone()))
                        .map(|s| s.tick_size)
                        .filter(|&t| t > 0.0)
                        .unwrap_or(0.01);
                    let entry = books
                        .entry(sym.clone())
                        .or_insert_with(|| (BTreeMap::new(), BTreeMap::new(), tick));
                    if msg_type.starts_with("subscribed") {
                        entry.0.clear();
                        entry.1.clear();
                        entry.2 = tick;
                    }
                    let apply_side = |map: &mut BTreeMap<i64, f64>, key: &str, t: f64| {
                        if let Some(arr) = ob.get(key).and_then(|v| v.as_array()) {
                            for row in arr {
                                let px = j_f64(row.get("price"));
                                let sz = j_f64(row.get("size"));
                                if px > 0.0 {
                                    let k = (px / t).round() as i64;
                                    if sz <= 1e-12 {
                                        map.remove(&k);
                                    } else {
                                        map.insert(k, sz);
                                    }
                                }
                            }
                        }
                    };
                    let t = entry.2;
                    apply_side(&mut entry.0, "bids", t);
                    apply_side(&mut entry.1, "asks", t);
                    if let (Some((&b_tick, &b_sz)), Some((&a_tick, &a_sz))) =
                        (entry.0.iter().next_back(), entry.1.iter().next())
                    {
                        if b_tick > a_tick {
                            // Crossed delta book: clear and wait for fresh levels
                            entry.0.clear();
                            entry.1.clear();
                            return;
                        }
                        let b = b_tick as f64 * t;
                        let a = a_tick as f64 * t;
                        if b > 0.0 && a >= b {
                            let prev_funding = self
                                .bbos
                                .read()
                                .get(&(self.venue_id, sym.clone()))
                                .map(|p| p.funding_rate_hourly)
                                .unwrap_or(0.0);
                            let bbo = MarketBbo {
                                bid: b,
                                ask: a,
                                bid_size: b_sz,
                                ask_size: a_sz,
                                mark: (b + a) * 0.5,
                                funding_rate_hourly: prev_funding,
                                ts_ms: now_ms(),
                            };
                            self.bbos.write().insert((self.venue_id, sym.clone()), bbo);
                            let _ = tx.try_send(VenueEvent::BboUpdated {
                                venue: self.venue_id,
                                symbol: sym,
                                bbo,
                            });
                        }
                    }
                }
            }
        } else if channel.starts_with("account_orders:") || channel.starts_with("account_orders/") {
            let is_snapshot = msg_type.starts_with("subscribed");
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
                        let oidx = o
                            .get("order_index")
                            .and_then(|v| {
                                v.as_i64()
                                    .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                            })
                            .unwrap_or(-1);
                        let oid = if oidx >= 0 {
                            oidx.to_string()
                        } else {
                            continue;
                        };
                        let cloid = o
                            .get("client_order_index")
                            .and_then(|v| {
                                v.as_i64()
                                    .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
                            })
                            .map(|n| n.to_string());
                        if let Some(ref c) = cloid {
                            self.cloid_to_order_index.write().insert(c.clone(), oidx);
                        }
                        let cum_filled = j_f64(o.get("filled_base_amount")).abs();
                        if is_snapshot {
                            // Seed baseline filled qty from initial snapshot without emitting stale fills
                            if cum_filled > 1e-12 {
                                self.order_filled_qty.lock().insert(oidx, cum_filled);
                            }
                            continue;
                        }
                        if cum_filled > 1e-12 {
                            let delta = {
                                let mut map = self.order_filled_qty.lock();
                                let prev = map.get(&oidx).copied().unwrap_or(0.0);
                                if cum_filled > prev + 1e-12 {
                                    map.insert(oidx, cum_filled);
                                    cum_filled - prev
                                } else {
                                    0.0
                                }
                            };
                            if delta > 1e-12 {
                                let is_ask = o
                                    .get("is_ask")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                let quote_amt = j_f64(o.get("filled_quote_amount")).abs();
                                let px = if quote_amt > 0.0 && cum_filled > 0.0 {
                                    quote_amt / cum_filled
                                } else {
                                    j_f64(o.get("price"))
                                };
                                let tif = o.get("time_in_force").and_then(|v| v.as_str()).unwrap_or("");
                                let is_maker = !tif.eq_ignore_ascii_case("immediate-or-cancel")
                                    && !tif.eq_ignore_ascii_case("ioc");
                                let (maker_bps, taker_bps) = self
                                    .specs
                                    .read()
                                    .get(&(self.venue_id, sym.clone()))
                                    .map(|s| (s.maker_fee_bps, s.taker_fee_bps))
                                    .unwrap_or_else(|| *self.account_fee_bps.read());
                                let fee_bps = if is_maker { maker_bps } else { taker_bps };
                                let fee_usd = (px * delta).abs() * (fee_bps / 1e4);
                                let trade_id = format!("lt:{}:{oidx}:{cum_filled:.8}", self.venue_id);
                                let _ = tx
                                    .send(VenueEvent::Fill(FillEvent {
                                        venue: self.venue_id,
                                        symbol: sym.clone(),
                                        trade_id,
                                        order_id: oid.clone(),
                                        client_order_id: cloid.clone(),
                                        side: if is_ask { Side::Sell } else { Side::Buy },
                                        price: px,
                                        qty: delta,
                                        fee_usd,
                                        is_maker,
                                        ts_ms: now_ms(),
                                    }))
                                    .await;
                            }
                        }
                        if matches!(
                            status,
                            "filled" | "canceled" | "cancelled" | "expired" | "canceled-post-only"
                        ) {
                            let _ = tx
                                .send(VenueEvent::OrderClosed {
                                    venue: self.venue_id,
                                    symbol: sym.clone(),
                                    order_id: oid,
                                    client_order_id: cloid,
                                    status: status.to_string(),
                                    filled_qty: Some(cum_filled),
                                })
                                .await;
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lighter_delta_orderbook_removes_zero_levels_and_keeps_true_bbo() {
        let specs: SharedSpecs = Arc::new(RwLock::new(HashMap::new()));
        let bbos: SharedBbos = Arc::new(RwLock::new(HashMap::new()));
        let venue = LighterVenue::new(
            VenueId::Lighter,
            None,
            None,
            None,
            None,
            true,
            12,
            specs.clone(),
            bbos.clone(),
        )
        .unwrap();
        specs.write().insert(
            (VenueId::Lighter, "ETH".into()),
            InstrumentSpec {
                venue: VenueId::Lighter,
                symbol: "ETH".into(),
                venue_symbol: "ETH".into(),
                market_id: 0,
                tick_size: 0.01,
                qty_step: 0.001,
                price_decimals: 2,
                size_decimals: 3,
                min_qty: 0.001,
                min_notional: 10.0,
                max_leverage: 20.0,
                maker_fee_bps: 0.0,
                taker_fee_bps: 0.0,
            },
        );
        venue.market_id_to_sym.write().insert(0, "ETH".into());

        let (tx, _rx) = mpsc::channel(16);
        let mut books = HashMap::new();

        // Snapshot with unsorted bids/asks
        let snap = json!({
            "type": "subscribed/order_book",
            "channel": "order_book:0",
            "order_book": {
                "bids": [{"price": "1350.00", "size": "2.0"}, {"price": "1355.00", "size": "1.5"}],
                "asks": [{"price": "1360.00", "size": "3.0"}, {"price": "1355.50", "size": "1.2"}]
            }
        });
        venue.handle_ws_msg(&snap, &mut books, &tx).await;
        let b1 = bbos.read().get(&(VenueId::Lighter, "ETH".into())).copied().unwrap();
        assert!((b1.bid - 1355.0).abs() < 1e-6);
        assert!((b1.ask - 1355.5).abs() < 1e-6);

        // Delta deletes 1355.00 bid and adds 1354.50 bid
        let delta = json!({
            "type": "update/order_book",
            "channel": "order_book:0",
            "order_book": {
                "bids": [{"price": "1355.00", "size": "0"}, {"price": "1354.50", "size": "4.0"}],
                "asks": []
            }
        });
        venue.handle_ws_msg(&delta, &mut books, &tx).await;
        let b2 = bbos.read().get(&(VenueId::Lighter, "ETH".into())).copied().unwrap();
        assert!((b2.bid - 1354.5).abs() < 1e-6);
        assert!((b2.ask - 1355.5).abs() < 1e-6);
    }

    #[tokio::test]
    async fn lighter_account_tier_fees_apply_to_maker_and_taker_fills() {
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
        let (m0, t0, _) = parse_account_fee_bps(&std_tier).unwrap();
        assert_eq!(m0, 0.0);
        assert_eq!(t0, 0.0);

        let specs: SharedSpecs = Arc::new(RwLock::new(HashMap::new()));
        let bbos: SharedBbos = Arc::new(RwLock::new(HashMap::new()));
        let venue = LighterVenue::new(
            VenueId::Lighter,
            None,
            None,
            None,
            None,
            true,
            12,
            specs.clone(),
            bbos.clone(),
        )
        .unwrap();
        specs.write().insert(
            (VenueId::Lighter, "BTC".into()),
            InstrumentSpec {
                venue: VenueId::Lighter,
                symbol: "BTC".into(),
                venue_symbol: "BTC".into(),
                market_id: 1,
                tick_size: 0.1,
                qty_step: 0.0001,
                price_decimals: 1,
                size_decimals: 4,
                min_qty: 0.0001,
                min_notional: 10.0,
                max_leverage: 20.0,
                maker_fee_bps: m,
                taker_fee_bps: t,
            },
        );
        venue.market_id_to_sym.write().insert(1, "BTC".into());

        let (tx, mut rx) = mpsc::channel(16);
        let mut books = HashMap::new();

        // Maker PostOnly fill ($200 notional @ 0.40bp = $0.008)
        let maker_msg = json!({
            "type": "update/account_orders",
            "channel": "account_orders:1:761752",
            "orders": {
                "1": [{
                    "order_index": 1001,
                    "client_order_index": 9001,
                    "status": "filled",
                    "is_ask": false,
                    "time_in_force": "post-only",
                    "filled_base_amount": "0.005",
                    "filled_quote_amount": "200.0",
                    "price": "40000.0"
                }]
            }
        });
        venue.handle_ws_msg(&maker_msg, &mut books, &tx).await;
        match rx.recv().await.unwrap() {
            VenueEvent::Fill(f) => {
                assert!(f.is_maker);
                assert!((f.fee_usd - 0.008).abs() < 1e-9, "got {}", f.fee_usd);
            }
            other => panic!("expected maker fill, got {:?}", other),
        }
        let _ = rx.recv().await; // OrderClosed

        // Taker IOC fill ($200 notional @ 2.80bp = $0.056)
        let taker_msg = json!({
            "type": "update/account_orders",
            "channel": "account_orders:1:761752",
            "orders": {
                "1": [{
                    "order_index": 1002,
                    "client_order_index": 9002,
                    "status": "filled",
                    "is_ask": true,
                    "time_in_force": "immediate-or-cancel",
                    "filled_base_amount": "0.005",
                    "filled_quote_amount": "200.0",
                    "price": "40000.0"
                }]
            }
        });
        venue.handle_ws_msg(&taker_msg, &mut books, &tx).await;
        match rx.recv().await.unwrap() {
            VenueEvent::Fill(f) => {
                assert!(!f.is_maker);
                assert!((f.fee_usd - 0.056).abs() < 1e-9, "got {}", f.fee_usd);
            }
            other => panic!("expected taker fill, got {:?}", other),
        }
    }
}
