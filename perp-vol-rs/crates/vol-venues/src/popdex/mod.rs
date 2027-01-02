pub mod signer;

use crate::popdex::signer::{
    decode_order_cancel_logs, decode_order_create_logs, encode_bytes32_ascii, encode_cancel_order,
    encode_place_order, encode_update_leverage, fixed18_from_decimal_str, pack_order_params,
    sanitize_client_order_id, snap_to_step_fixed18, DEFAULT_PRECOMPILE_GAS_LIMIT, ORDER_CONTRACT,
    ORDER_TYPE_LIMIT, SIDE_BUY, SIDE_SELL, TIF_GTC, TIF_IOC, TIF_POST_ONLY, USER_CONFIG_CONTRACT,
    ZERO_ADDRESS,
};
pub use crate::popdex::signer::{
    NonceParity, PopDexSigner, POPDEX_MAINNET_CHAIN_ID, POPDEX_TESTNET_CHAIN_ID,
};
use crate::traits::{
    FillDeduper, PacerStats, PlaceLimitReq, SharedBbos, SharedSpecs, SlidingPacer, SubmitOutcome,
    VenueEvent, VolVenue,
};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use parking_lot::{Mutex, RwLock};
use reqwest::Client;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};
use vol_core::{
    canonical_symbol, now_ms, AccountSnapshot, ExchangeOrder, FillEvent, InstrumentSpec, MarketBbo,
    OrderPolicy, PositionSnapshot, Side, VenueId,
};

pub const POPDEX_REST_URL: &str = "https://api.popdex.xyz";
pub const POPDEX_RPC_URL: &str = "https://api.popdex.xyz/api/v1/web3/rpc";
pub const POPDEX_WS_URL: &str = "wss://ws.popdex.xyz/v1/ws/public";
pub const POPDEX_TESTNET_REST_URL: &str = "https://testnet-api.popdex.xyz";
pub const POPDEX_TESTNET_RPC_URL: &str = "https://testnet-api.popdex.xyz/api/v1/web3/rpc";
pub const POPDEX_TESTNET_WS_URL: &str = "wss://testnet-ws.popdex.xyz/v1/ws/public";
pub const POPDEX_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const DEFAULT_MAKER_FEE_BPS: f64 = 1.0;
const DEFAULT_TAKER_FEE_BPS: f64 = 3.2;

#[derive(Debug, Clone)]
struct PopDexSymbolMeta {
    symbol_id: u16,
    venue_symbol: String,
    tick_18: u128,
    lot_18: u128,
}

fn j_f64(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

fn decimals_from_step_str(s: &str) -> u32 {
    if let Some((_, frac)) = s.trim().split_once('.') {
        frac.trim_end_matches('0').len() as u32
    } else {
        0
    }
}

pub struct PopDexVenue {
    rest_url: String,
    rpc_url: String,
    ws_url: String,
    http: Client,
    signer: Option<Arc<PopDexSigner>>,
    specs: SharedSpecs,
    bbos: SharedBbos,
    /// canonical symbol (e.g. "BTC") -> PopDexSymbolMeta
    sym_meta: Arc<RwLock<HashMap<String, PopDexSymbolMeta>>>,
    /// venue symbol (e.g. "BTCUSDT") -> canonical symbol ("BTC")
    venue_to_canon: Arc<RwLock<HashMap<String, String>>>,
    pacer: SlidingPacer,
    stream_ok: Arc<AtomicBool>,
    deduper: Arc<Mutex<FillDeduper>>,
    rpc_req_id: AtomicU64,
}

impl PopDexVenue {
    pub fn new(
        mainnet: bool,
        main_address: Option<&str>,
        agent_private_key: Option<&str>,
        max_reqs_per_10s: usize,
        specs: SharedSpecs,
        bbos: SharedBbos,
    ) -> Result<Self> {
        let (rest_url, rpc_url, ws_url, chain_id) = if mainnet {
            (
                POPDEX_REST_URL.to_string(),
                POPDEX_RPC_URL.to_string(),
                POPDEX_WS_URL.to_string(),
                POPDEX_MAINNET_CHAIN_ID,
            )
        } else {
            (
                POPDEX_TESTNET_REST_URL.to_string(),
                POPDEX_TESTNET_RPC_URL.to_string(),
                POPDEX_TESTNET_WS_URL.to_string(),
                POPDEX_TESTNET_CHAIN_ID,
            )
        };
        let signer = match (main_address, agent_private_key) {
            (Some(addr), Some(pk)) if !addr.trim().is_empty() && !pk.trim().is_empty() => {
                // Odd millisecond nonce parity -> 100% disjoint from perp-arb-rs (Even parity)
                Some(Arc::new(PopDexSigner::from_hex(
                    pk,
                    Some(addr),
                    chain_id,
                    NonceParity::Odd,
                )?))
            }
            _ => None,
        };
        let http = Client::builder()
            .user_agent(POPDEX_USER_AGENT)
            .pool_idle_timeout(Duration::from_secs(75))
            .tcp_keepalive(Duration::from_secs(20))
            .timeout(Duration::from_secs(12))
            .build()?;

        let cap = max_reqs_per_10s.clamp(2, 30);
        let spacing_ms = (10_000 / cap as u64).clamp(150, 1500);
        Ok(Self {
            rest_url,
            rpc_url,
            ws_url,
            http,
            signer,
            specs,
            bbos,
            sym_meta: Arc::new(RwLock::new(HashMap::new())),
            venue_to_canon: Arc::new(RwLock::new(HashMap::new())),
            pacer: SlidingPacer::new(
                cap,
                Duration::from_secs(10),
                Duration::from_millis(spacing_ms),
            ),
            stream_ok: Arc::new(AtomicBool::new(false)),
            deduper: Arc::new(Mutex::new(FillDeduper::new(4096))),
            rpc_req_id: AtomicU64::new(1),
        })
    }

    async fn rpc_call(&self, method: &str, params: Value) -> Result<Value> {
        let id = self.rpc_req_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id.to_string(),
            "method": method,
            "params": params,
        });
        let resp = self.http.post(&self.rpc_url).json(&payload).send().await?;
        let status = resp.status();
        if status.as_u16() == 429 {
            self.pacer.note_cooldown(Duration::from_secs(3));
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

    async fn send_precompile_tx(&self, to: &[u8; 20], data: &[u8]) -> Result<(String, Value)> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("PopDEX credentials not configured"))?;
        self.pacer.acquire().await;
        let nonce = signer.next_agent_nonce();
        let (raw, _hash) = signer.sign_legacy_tx(nonce, 0, DEFAULT_PRECOMPILE_GAS_LIMIT, to, data)?;
        let raw_hex = format!("0x{}", hex::encode(&raw));
        let tx_hash = self
            .rpc_call("eth_sendRawTransaction", json!([raw_hex]))
            .await?
            .as_str()
            .ok_or_else(|| anyhow!("missing txHash"))?
            .to_string();

        let mut receipt = Value::Null;
        for attempt in 0..40 {
            if let Ok(val) = self
                .rpc_call("eth_getTransactionReceipt", json!([tx_hash]))
                .await
            {
                if val.is_object() {
                    receipt = val;
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(if attempt < 10 { 80 } else { 200 })).await;
        }
        if !receipt.is_object() {
            return Err(anyhow!("TIMEOUT waiting receipt for tx {tx_hash}"));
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
                .and_then(|v| v.get("message").and_then(|m| m.as_str()).map(|s| s.to_string()))
                .unwrap_or_else(|| "tx reverted".into());
            self.pacer.note_cooldown(Duration::from_secs(2));
            return Err(anyhow!("TX_FAILED: {reason}"));
        }
        Ok((tx_hash, receipt))
    }

    async fn fetch_order_fill_summary(&self, order_id: &str) -> Option<(f64, Option<f64>)> {
        let wallet = self.signer.as_ref()?.main_address_hex();
        let url = format!("{}/api/v1/account/{wallet}/order", self.rest_url);
        if let Ok(resp) = self.http.get(&url).query(&[("orderId", order_id)]).send().await {
            if let Ok(body) = resp.json::<Value>().await {
                if body.get("code").and_then(|c| c.as_str()) == Some("200") {
                    if let Some(d) = body.get("data").filter(|v| v.is_object()) {
                        let fq = j_f64(d.get("filledQty"));
                        let avg = j_f64(d.get("avgDealPrice"));
                        return Some((fq, if avg > 0.0 { Some(avg) } else { None }));
                    }
                }
            }
        }
        let fills_url = format!("{}/api/v1/account/{wallet}/trade/fills", self.rest_url);
        if let Ok(resp) = self
            .http
            .get(&fills_url)
            .query(&[("orderId", order_id), ("category", "Futures")])
            .send()
            .await
        {
            if let Ok(body) = resp.json::<Value>().await {
                if let Some(rows) = body.get("data").and_then(|d| d.as_array()) {
                    let mut q_sum = 0.0;
                    let mut v_sum = 0.0;
                    for r in rows {
                        let q = j_f64(r.get("execQty"));
                        let p = j_f64(r.get("execPrice"));
                        if q > 0.0 && p > 0.0 {
                            q_sum += q;
                            v_sum += q * p;
                        }
                    }
                    if q_sum > 0.0 {
                        return Some((q_sum, Some(v_sum / q_sum)));
                    }
                }
            }
        }
        None
    }

    fn resolve_meta(&self, canon_sym: &str) -> Option<PopDexSymbolMeta> {
        let cu = canonical_symbol(canon_sym);
        self.sym_meta.read().get(&cu).cloned()
    }

    pub(crate) fn parse_order_terminal_check(order_body: &Value, order_id: &str) -> Result<f64> {
        if order_body.get("code").and_then(|c| c.as_str()) != Some("200") {
            return Err(anyhow!("PopDEX order lookup non-200 for {order_id}: {order_body}"));
        }
        let Some(d) = order_body.get("data").filter(|v| v.is_object()) else {
            return Err(anyhow!("PopDEX order lookup missing data object for {order_id}"));
        };
        let status = d.get("status").and_then(|s| s.as_str()).unwrap_or("");
        if !matches!(
            status,
            "FullyFilled" | "Cancelled" | "PartiallyFilledCancelled" | "Rejected"
        ) {
            return Err(anyhow!(
                "PopDEX order {order_id} not terminal yet (status={status})"
            ));
        }
        Ok(j_f64(d.get("filledQty")).abs())
    }

    pub(crate) fn parse_order_fills_rows(
        fills_body: &Value,
        default_canon_sym: &str,
        order_id: &str,
        expected_filled: f64,
        v2c: &HashMap<String, String>,
    ) -> Result<Vec<FillEvent>> {
        if fills_body.get("code").and_then(|c| c.as_str()) != Some("200") {
            return Err(anyhow!(
                "PopDEX trade/fills non-200 for {order_id}: {fills_body}"
            ));
        }
        let rows = fills_body
            .get("data")
            .and_then(|d| d.as_array())
            .ok_or_else(|| anyhow!("PopDEX trade/fills missing data array for {order_id}"))?;
        let mut out = Vec::with_capacity(rows.len());
        let mut sum_qty = 0.0;
        for row in rows {
            let row_oid = row.get("orderId").and_then(|x| x.as_str()).unwrap_or("");
            if !row_oid.is_empty() && row_oid != order_id {
                continue;
            }
            let exec_id = row
                .get("execId")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            let qty = j_f64(row.get("execQty")).abs();
            let price = j_f64(row.get("execPrice"));
            if exec_id.is_empty() || qty <= 0.0 || price <= 0.0 {
                continue;
            }
            let vs = row
                .get("symbol")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_uppercase();
            let canon = if vs.is_empty() {
                canonical_symbol(default_canon_sym)
            } else {
                v2c.get(&vs)
                    .cloned()
                    .unwrap_or_else(|| canonical_symbol(&vs))
            };
            let side = match row.get("side").and_then(|s| s.as_str()) {
                Some("Buy") | Some("buy") => Side::Buy,
                _ => Side::Sell,
            };
            let fee_usd = row
                .get("feeDetail")
                .and_then(|f| f.as_array())
                .map(|arr| arr.iter().map(|i| j_f64(i.get("fee"))).sum::<f64>())
                .unwrap_or(0.0);
            let is_maker = row
                .get("tradeScope")
                .and_then(|s| s.as_str())
                .map(|s| s.eq_ignore_ascii_case("Maker"))
                .unwrap_or(false);
            let cloid = row
                .get("clientOid")
                .and_then(|x| x.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let ts_ms = j_f64(row.get("updatedAt").or_else(|| row.get("createdAt"))) as i64;
            sum_qty += qty;
            out.push(FillEvent {
                venue: VenueId::PopDex,
                symbol: canon,
                trade_id: exec_id,
                order_id: order_id.to_string(),
                client_order_id: cloid,
                side,
                price,
                qty,
                fee_usd,
                is_maker,
                ts_ms: if ts_ms > 0 { ts_ms } else { now_ms() },
            });
        }
        if expected_filled > 1e-12 && sum_qty + 1e-6 < expected_filled {
            return Err(anyhow!(
                "PopDEX trade/fills incomplete for {order_id}: sum_qty={sum_qty} < expected={expected_filled}"
            ));
        }
        Ok(out)
    }
}

#[async_trait]
impl VolVenue for PopDexVenue {
    fn venue_id(&self) -> VenueId {
        VenueId::PopDex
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
        let resp = self
            .http
            .get(format!("{}/api/v1/config/symbols", self.rest_url))
            .query(&[("category", "Futures")])
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(anyhow!("PopDEX config/symbols HTTP {}", resp.status()));
        }
        let body: Value = resp.json().await?;
        let rows = body
            .get("data")
            .and_then(|d| d.as_array())
            .cloned()
            .unwrap_or_default();

        // Best-effort VIP0 fee lookup
        let (mut maker_bps, mut taker_bps) = (DEFAULT_MAKER_FEE_BPS, DEFAULT_TAKER_FEE_BPS);
        if let Ok(fr_resp) = self
            .http
            .get(format!("{}/api/v1/config/fee-rate", self.rest_url))
            .query(&[("category", "Futures"), ("symbol", "BTCUSDT")])
            .send()
            .await
        {
            if let Ok(fr_body) = fr_resp.json::<Value>().await {
                if let Some(vip0) = fr_body
                    .get("data")
                    .and_then(|d| d.as_array())
                    .and_then(|a| a.first())
                    .and_then(|r| r.get("feeRates"))
                    .and_then(|f| f.as_array())
                    .and_then(|arr| {
                        arr.iter()
                            .find(|r| r.get("vipLevel").and_then(|v| v.as_str()) == Some("0"))
                            .or_else(|| arr.first())
                    })
                {
                    let mk = j_f64(vip0.get("makerFeeRate")) * 10_000.0;
                    let tk = j_f64(vip0.get("takerFeeRate")) * 10_000.0;
                    if mk >= 0.0 && tk > 0.0 {
                        maker_bps = mk;
                        taker_bps = tk;
                    }
                }
            }
        }

        let mut specs_out = Vec::with_capacity(rows.len());
        {
            let mut s_guard = self.specs.write();
            let mut m_guard = self.sym_meta.write();
            let mut v2c_guard = self.venue_to_canon.write();

            for row in rows {
                let status = row
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Trading");
                if !status.eq_ignore_ascii_case("Trading") {
                    continue;
                }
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
                let base_tok = row
                    .get("baseToken")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_uppercase())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| canonical_symbol(&venue_sym));
                let canon = canonical_symbol(&base_tok);
                let tick_str = row.get("tickSize").and_then(|v| v.as_str()).unwrap_or("0.01");
                let lot_str = row.get("lotSize").and_then(|v| v.as_str()).unwrap_or("0.001");
                let Ok(tick_18) = fixed18_from_decimal_str(tick_str) else {
                    continue;
                };
                let Ok(lot_18) = fixed18_from_decimal_str(lot_str) else {
                    continue;
                };
                if tick_18 == 0 || lot_18 == 0 {
                    continue;
                }
                let tick_size = j_f64(row.get("tickSize"));
                let qty_step = j_f64(row.get("lotSize"));
                let price_decimals = row
                    .get("pricePrecision")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_else(|| decimals_from_step_str(tick_str));
                let size_decimals = row
                    .get("baseTokenPrecision")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or_else(|| decimals_from_step_str(lot_str));
                let min_qty = j_f64(row.get("minQty")).max(qty_step);
                let min_notional = j_f64(row.get("minNotional")).max(5.0);
                let max_leverage = j_f64(row.get("maxLeverage"))
                    .max(j_f64(row.get("defaultLeverage")))
                    .max(5.0);

                let spec = InstrumentSpec {
                    venue: VenueId::PopDex,
                    symbol: canon.clone(),
                    venue_symbol: venue_sym.clone(),
                    market_id: symbol_id as i64,
                    tick_size,
                    qty_step,
                    price_decimals,
                    size_decimals,
                    min_qty,
                    min_notional,
                    max_leverage,
                    maker_fee_bps: maker_bps,
                    taker_fee_bps: taker_bps,
                };
                s_guard.insert((VenueId::PopDex, canon.clone()), spec.clone());
                m_guard.insert(
                    canon.clone(),
                    PopDexSymbolMeta {
                        symbol_id,
                        venue_symbol: venue_sym.clone(),
                        tick_18,
                        lot_18,
                    },
                );
                v2c_guard.insert(venue_sym, canon);
                specs_out.push(spec);
            }
        }

        // Best-effort seed initial BBOs & 1h funding rates from paginated tickers
        let mut cursor = "0".to_string();
        let mut seen = HashSet::new();
        let ts = now_ms();
        for _ in 0..12 {
            let Ok(tr) = self
                .http
                .get(format!("{}/api/v1/market/tickers", self.rest_url))
                .query(&[("category", "Futures"), ("cursor", cursor.as_str())])
                .send()
                .await
            else {
                break;
            };
            let Ok(tb) = tr.json::<Value>().await else {
                break;
            };
            let Some(arr) = tb.get("data").and_then(|d| d.as_array()) else {
                break;
            };
            if arr.is_empty() {
                break;
            }
            let mut added = 0usize;
            {
                let v2c = self.venue_to_canon.read();
                let mut b_guard = self.bbos.write();
                for row in arr {
                    let vs = row
                        .get("symbol")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_uppercase();
                    if vs.is_empty() || !seen.insert(vs.clone()) {
                        continue;
                    }
                    let Some(canon) = v2c.get(&vs).cloned() else {
                        continue;
                    };
                    let bid = j_f64(row.get("bid1Price"));
                    let ask = j_f64(row.get("ask1Price"));
                    let mark = j_f64(row.get("markPrice"));
                    let fr = j_f64(row.get("fundingRate"));
                    if bid > 0.0 && ask > 0.0 {
                        b_guard.insert(
                            (VenueId::PopDex, canon),
                            MarketBbo {
                                bid,
                                ask,
                                bid_size: 0.0,
                                ask_size: 0.0,
                                mark: if mark > 0.0 { mark } else { 0.5 * (bid + ask) },
                                funding_rate_hourly: fr,
                                ts_ms: ts,
                            },
                        );
                        added += 1;
                    }
                }
            }
            let next_c = tb
                .get("cursor")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if next_c.is_empty() || next_c == cursor || added == 0 {
                break;
            }
            cursor = next_c;
        }

        info!(
            "[vol-popdex] loaded {} futures specs (maker={:.2}bp taker={:.2}bp)",
            specs_out.len(),
            maker_bps,
            taker_bps
        );
        Ok(specs_out)
    }

    async fn fetch_bbo(&self, sym: &str) -> Result<MarketBbo> {
        let canon = canonical_symbol(sym);
        if let Some(cached) = self.bbos.read().get(&(VenueId::PopDex, canon.clone())) {
            if now_ms() - cached.ts_ms < 2_500 && cached.is_valid() {
                return Ok(*cached);
            }
        }
        let meta = self
            .resolve_meta(&canon)
            .ok_or_else(|| anyhow!("unknown PopDEX symbol {canon}"))?;
        let resp = self
            .http
            .get(format!("{}/api/v1/market/orderbook", self.rest_url))
            .query(&[
                ("category", "Futures"),
                ("symbol", meta.venue_symbol.as_str()),
                ("levels", "5"),
            ])
            .send()
            .await?;
        let body: Value = resp.json().await?;
        let data = body
            .get("data")
            .ok_or_else(|| anyhow!("missing orderbook data for {canon}"))?;
        let (bid, bid_sz) = data
            .get("bids")
            .and_then(|b| b.as_array())
            .and_then(|a| a.first())
            .and_then(|r| r.as_array())
            .map(|r| (j_f64(r.first()), j_f64(r.get(1))))
            .unwrap_or((0.0, 0.0));
        let (ask, ask_sz) = data
            .get("asks")
            .and_then(|a| a.as_array())
            .and_then(|a| a.first())
            .and_then(|r| r.as_array())
            .map(|r| (j_f64(r.first()), j_f64(r.get(1))))
            .unwrap_or((0.0, 0.0));
        if !(bid > 0.0 && ask >= bid) {
            return Err(anyhow!("invalid PopDEX BBO for {canon}: {bid}/{ask}"));
        }
        let prev_fr = self
            .bbos
            .read()
            .get(&(VenueId::PopDex, canon.clone()))
            .map(|b| b.funding_rate_hourly)
            .unwrap_or(0.0);
        let bbo = MarketBbo {
            bid,
            ask,
            bid_size: bid_sz,
            ask_size: ask_sz,
            mark: 0.5 * (bid + ask),
            funding_rate_hourly: prev_fr,
            ts_ms: now_ms(),
        };
        self.bbos.write().insert((VenueId::PopDex, canon), bbo);
        Ok(bbo)
    }

    async fn fetch_account_snapshot(&self) -> Result<AccountSnapshot> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("PopDEX credentials not configured"))?;
        let wallet = signer.main_address_hex();

        let ov_body: Value = self
            .http
            .get(format!("{}/api/v1/account/{wallet}/overview", self.rest_url))
            .send()
            .await?
            .json()
            .await?;
        if ov_body.get("code").and_then(|c| c.as_str()) != Some("200") {
            return Err(anyhow!(
                "PopDEX overview error: {}",
                ov_body.get("msg").and_then(|m| m.as_str()).unwrap_or("unknown")
            ));
        }
        let ov = ov_body.get("data").cloned().unwrap_or(Value::Null);
        let equity_usd = j_f64(ov.get("accountEquity"));
        let free_margin_usd = j_f64(ov.get("availableMargin"));
        let margin_used_usd = j_f64(ov.get("initialMargin"));

        let pos_body: Value = self
            .http
            .get(format!("{}/api/v1/account/{wallet}/positions", self.rest_url))
            .send()
            .await?
            .json()
            .await?;
        let pos_rows = pos_body
            .get("data")
            .and_then(|d| d.as_array())
            .cloned()
            .unwrap_or_default();

        let mut positions = Vec::new();
        for row in pos_rows {
            let hold = j_f64(row.get("holdQty")).abs();
            if hold <= 1e-12 {
                continue;
            }
            let side_str = row
                .get("positionSide")
                .and_then(|s| s.as_str())
                .unwrap_or("Long");
            let qty = if side_str.eq_ignore_ascii_case("Short") {
                -hold
            } else {
                hold
            };
            let vs = row
                .get("symbol")
                .and_then(|s| s.as_str())
                .unwrap_or("")
                .trim()
                .to_uppercase();
            let canon = self
                .venue_to_canon
                .read()
                .get(&vs)
                .cloned()
                .unwrap_or_else(|| canonical_symbol(&vs));
            let liq = j_f64(row.get("liquidationPrice"));
            positions.push(PositionSnapshot {
                venue: VenueId::PopDex,
                symbol: canon,
                qty,
                entry_price: j_f64(row.get("avgOpenPrice")),
                mark_price: j_f64(row.get("markPrice")),
                unrealized_pnl: j_f64(row.get("unPnl")),
                liq_price: if liq > 0.0 { Some(liq) } else { None },
                leverage: j_f64(row.get("symbolLeverage")).max(1.0),
            });
        }

        Ok(AccountSnapshot {
            venue: VenueId::PopDex,
            equity_usd,
            free_margin_usd,
            margin_used_usd,
            positions,
            ts_ms: now_ms(),
        })
    }

    async fn fetch_open_orders(&self, canonical_filter: Option<&str>) -> Result<Vec<ExchangeOrder>> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("PopDEX credentials not configured"))?;
        let wallet = signer.main_address_hex();
        let mut req = self
            .http
            .get(format!("{}/api/v1/account/{wallet}/orders", self.rest_url))
            .query(&[("category", "Futures")]);
        if let Some(csym) = canonical_filter {
            if let Some(meta) = self.resolve_meta(csym) {
                req = req.query(&[("symbol", meta.venue_symbol.as_str())]);
            }
        }
        let body: Value = req.send().await?.json().await?;
        let rows = body
            .get("data")
            .and_then(|d| d.as_array())
            .cloned()
            .unwrap_or_default();

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let oid = row
                .get("orderId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if oid.is_empty() {
                continue;
            }
            let vs = row
                .get("symbol")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_uppercase();
            let canon = self
                .venue_to_canon
                .read()
                .get(&vs)
                .cloned()
                .unwrap_or_else(|| canonical_symbol(&vs));
            let side = match row.get("side").and_then(|s| s.as_str()) {
                Some("Buy") | Some("buy") => Side::Buy,
                _ => Side::Sell,
            };
            let cloid = row
                .get("clientOid")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            out.push(ExchangeOrder {
                venue: VenueId::PopDex,
                symbol: canon,
                order_id: oid,
                client_order_id: cloid,
                side,
                price: j_f64(row.get("price")),
                qty: j_f64(row.get("qty")),
                filled_qty: j_f64(row.get("filledQty")),
                reduce_only: row
                    .get("reduceOnly")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                status: row
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("NewAccept")
                    .to_string(),
                ts_ms: j_f64(row.get("updatedAt").or_else(|| row.get("createdAt"))) as i64,
            });
        }
        Ok(out)
    }

    async fn set_leverage(&self, sym: &str, leverage: u32) -> Result<()> {
        let Some(signer) = self.signer.as_ref() else {
            return Ok(());
        };
        let Some(meta) = self.resolve_meta(sym) else {
            return Ok(());
        };
        let lev = leverage.clamp(1, 20) as u8;
        let data = encode_update_leverage(&signer.main_address, lev, meta.symbol_id);
        let _ = self.send_precompile_tx(&USER_CONFIG_CONTRACT, &data).await?;
        Ok(())
    }

    async fn place_limit(&self, req: PlaceLimitReq) -> SubmitOutcome {
        let clean_cloid = sanitize_client_order_id(&req.client_order_id);
        let Some(signer) = self.signer.as_ref() else {
            return SubmitOutcome::err(clean_cloid, "PopDEX credentials not configured");
        };
        let Some(meta) = self.resolve_meta(&req.symbol) else {
            return SubmitOutcome::err(clean_cloid, format!("unknown PopDEX symbol {}", req.symbol));
        };

        let round_up = match req.policy {
            OrderPolicy::Ioc => req.side == Side::Buy,
            OrderPolicy::PostOnly | OrderPolicy::Gtc => req.side == Side::Sell,
        };
        let Ok((price_18, snapped_px)) = snap_to_step_fixed18(req.price, meta.tick_18, round_up)
        else {
            return SubmitOutcome::err(clean_cloid, format!("invalid price {}", req.price));
        };
        let Ok((qty_18, snapped_qty)) = snap_to_step_fixed18(req.qty, meta.lot_18, false) else {
            return SubmitOutcome::err(clean_cloid, format!("invalid qty {}", req.qty));
        };
        if price_18 == 0 || qty_18 == 0 {
            return SubmitOutcome::err(clean_cloid, "snapped price or qty is zero");
        }
        let cloid_b32 = encode_bytes32_ascii(&clean_cloid).unwrap_or([0u8; 32]);
        let side_b = if req.side == Side::Buy { SIDE_BUY } else { SIDE_SELL };
        let tif_b = match req.policy {
            OrderPolicy::PostOnly => TIF_POST_ONLY,
            OrderPolicy::Gtc => TIF_GTC,
            OrderPolicy::Ioc => TIF_IOC,
        };
        let params = pack_order_params(ORDER_TYPE_LIMIT, side_b, tif_b, req.reduce_only);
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
                let Some(ev) = decode_order_create_logs(&logs) else {
                    return SubmitOutcome::err(clean_cloid, "no OrderCreate event in receipt");
                };
                if !ev.succeeded {
                    if ev.code == 14203 {
                        return SubmitOutcome::post_only_cross(clean_cloid);
                    }
                    if matches!(ev.code, 10800..=10802) {
                        self.pacer.note_cooldown(Duration::from_secs(3));
                        return SubmitOutcome::rate_limit(
                            clean_cloid,
                            format!("PopDEX rate limit code={}", ev.code),
                        );
                    }
                    return SubmitOutcome::err(clean_cloid, format!("PopDEX OrderCreate code={}", ev.code));
                }
                let oid = ev.order_id.to_string();
                let mut out = SubmitOutcome::ok(oid.clone(), clean_cloid);
                if req.policy == OrderPolicy::Ioc {
                    if let Some((fq, avg)) = self.fetch_order_fill_summary(&oid).await {
                        out.filled_qty = fq;
                        out.avg_px = avg.or(Some(snapped_px));
                    } else if ev.status == 5 {
                        out.filled_qty = snapped_qty;
                        out.avg_px = Some(snapped_px);
                    }
                }
                out
            }
            Err(e) => {
                let es = e.to_string();
                if es.contains("RATE_LIMIT") || es.contains("429") || es.contains("quota") {
                    SubmitOutcome::rate_limit(clean_cloid, es)
                } else {
                    SubmitOutcome::err(clean_cloid, es)
                }
            }
        }
    }

    async fn cancel_order(
        &self,
        _canonical_symbol: &str,
        order_id: &str,
        client_order_id: Option<&str>,
    ) -> Result<()> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("PopDEX credentials not configured"))?;
        let oid_u128: u128 = order_id.trim().parse().unwrap_or(0);
        let cloid_b32 = if oid_u128 == 0 {
            let c = sanitize_client_order_id(client_order_id.unwrap_or(""));
            encode_bytes32_ascii(&c).unwrap_or([0u8; 32])
        } else {
            [0u8; 32]
        };
        if oid_u128 == 0 && cloid_b32 == [0u8; 32] {
            return Err(anyhow!("cancel_order requires order_id or client_order_id"));
        }
        let data = encode_cancel_order(&signer.main_address, oid_u128, &cloid_b32);
        let (_tx, receipt) = self.send_precompile_tx(&ORDER_CONTRACT, &data).await?;
        let logs = receipt
            .get("logs")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        if let Some(ev) = decode_order_cancel_logs(&logs) {
            if !ev.succeeded && !matches!(ev.code, 13100 | 13201) {
                return Err(anyhow!("PopDEX OrderCancel code={}", ev.code));
            }
        }
        Ok(())
    }

    fn supports_order_fill_lookup(&self) -> bool {
        true
    }

    async fn fetch_order_fills(
        &self,
        canonical_sym: &str,
        order_id: &str,
        _client_order_id: Option<&str>,
    ) -> Result<Option<Vec<FillEvent>>> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("PopDEX credentials not configured"))?;
        let wallet = signer.main_address_hex();
        let order_url = format!("{}/api/v1/account/{wallet}/order", self.rest_url);
        let order_resp = self
            .http
            .get(&order_url)
            .query(&[("orderId", order_id)])
            .send()
            .await?;
        if !order_resp.status().is_success() {
            return Err(anyhow!(
                "PopDEX order lookup HTTP {} for {}",
                order_resp.status(),
                order_id
            ));
        }
        let order_body: Value = order_resp.json().await?;
        let expected_filled = Self::parse_order_terminal_check(&order_body, order_id)?;
        if expected_filled <= 1e-12 {
            return Ok(Some(Vec::new()));
        }
        let fills_url = format!("{}/api/v1/account/{wallet}/trade/fills", self.rest_url);
        let fills_resp = self
            .http
            .get(&fills_url)
            .query(&[("orderId", order_id), ("category", "Futures")])
            .send()
            .await?;
        if !fills_resp.status().is_success() {
            return Err(anyhow!(
                "PopDEX trade/fills HTTP {} for {}",
                fills_resp.status(),
                order_id
            ));
        }
        let fills_body: Value = fills_resp.json().await?;
        let v2c = self.venue_to_canon.read().clone();
        let fills = Self::parse_order_fills_rows(
            &fills_body,
            canonical_sym,
            order_id,
            expected_filled,
            &v2c,
        )?;
        Ok(Some(fills))
    }

    async fn start_streams(
        self: Arc<Self>,
        canonical_symbols: Vec<String>,
        tx: mpsc::Sender<VenueEvent>,
        mut shutdown: watch::Receiver<bool>,
    ) {
        let mut backoff_ms = 1000u64;
        while !*shutdown.borrow() {
            let venue_syms: Vec<String> = canonical_symbols
                .iter()
                .filter_map(|c| self.resolve_meta(c).map(|m| m.venue_symbol))
                .collect();
            if venue_syms.is_empty() {
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }

            match tokio_tungstenite::connect_async(&self.ws_url).await {
                Ok((ws, _)) => {
                    backoff_ms = 1000;
                    let (mut write, mut read) = ws.split();

                    let mut sub_ok = true;
                    // Subscribe books5 + ticker (for live 1h funding rate) in compact chunks (< 4096 bytes)
                    for chunk in venue_syms.chunks(10) {
                        let mut args = Vec::with_capacity(chunk.len() * 2);
                        for s in chunk {
                            args.push(json!({"category": "Futures", "topic": "books5", "symbol": s}));
                            args.push(json!({"category": "Futures", "topic": "ticker", "symbol": s}));
                        }
                        if write
                            .send(Message::Text(json!({"op": "subscribe", "args": args}).to_string()))
                            .await
                            .is_err()
                        {
                            sub_ok = false;
                            break;
                        }
                    }

                    if let Some(signer) = &self.signer {
                        let w = signer.main_address_hex();
                        let priv_msg = json!({
                            "op": "subscribe",
                            "args": [
                                {"walletId": w, "topic": "order"},
                                {"walletId": w, "topic": "fill"}
                            ]
                        })
                        .to_string();
                        if write.send(Message::Text(priv_msg)).await.is_err() {
                            sub_ok = false;
                        }
                    }

                    if !sub_ok {
                        warn!("[vol-popdex] WS subscribe failed; reconnecting");
                        continue;
                    }

                    self.stream_ok.store(true, Ordering::SeqCst);
                    let _ = tx.send(VenueEvent::StreamUp(VenueId::PopDex)).await;
                    info!(
                        "[vol-popdex] WS connected ({} symbols, private={})",
                        venue_syms.len(),
                        self.signer.is_some()
                    );

                    let mut ping_iv = tokio::time::interval(Duration::from_secs(25));
                    ping_iv.tick().await;
                    let mut last_rx = Instant::now();

                    loop {
                        tokio::select! {
                            _ = shutdown.changed() => {
                                if *shutdown.borrow() { break; }
                            }
                            _ = ping_iv.tick() => {
                                if last_rx.elapsed() > Duration::from_secs(75) {
                                    warn!("[vol-popdex] WS idle >75s; reconnecting");
                                    break;
                                }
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
                                            self.handle_ws_frame(&v, &tx).await;
                                        }
                                    }
                                    Some(Ok(Message::Ping(p))) => {
                                        last_rx = Instant::now();
                                        let _ = write.send(Message::Pong(p)).await;
                                    }
                                    Some(Ok(Message::Pong(_))) => {
                                        last_rx = Instant::now();
                                    }
                                    Some(Ok(Message::Close(_))) | None => break,
                                    Some(Err(e)) => {
                                        warn!("[vol-popdex] WS read err: {e}");
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }

                    self.stream_ok.store(false, Ordering::SeqCst);
                    let _ = tx
                        .send(VenueEvent::StreamDown {
                            venue: VenueId::PopDex,
                            reason: "ws disconnected".into(),
                        })
                        .await;
                }
                Err(e) => {
                    warn!("[vol-popdex] WS connect failed: {e}");
                }
            }

            if *shutdown.borrow() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
            backoff_ms = (backoff_ms * 2).min(15_000);
        }
    }
}

impl PopDexVenue {
    async fn handle_ws_frame(&self, v: &Value, tx: &mpsc::Sender<VenueEvent>) {
        if v.get("event").is_some() {
            return;
        }
        let topic = v
            .get("arg")
            .and_then(|a| a.get("topic"))
            .and_then(|t| t.as_str())
            .unwrap_or("");

        match topic {
            "books1" | "books5" | "books50" => {
                let vs = v
                    .get("arg")
                    .and_then(|a| a.get("symbol"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_uppercase();
                let Some(canon) = self.venue_to_canon.read().get(&vs).cloned() else {
                    return;
                };
                let Some(data) = v.get("data") else {
                    return;
                };
                let (bid, bid_sz) = data
                    .get("b")
                    .and_then(|b| b.as_array())
                    .and_then(|a| a.first())
                    .and_then(|r| r.as_array())
                    .map(|r| (j_f64(r.first()), j_f64(r.get(1))))
                    .unwrap_or((0.0, 0.0));
                let (ask, ask_sz) = data
                    .get("a")
                    .and_then(|a| a.as_array())
                    .and_then(|a| a.first())
                    .and_then(|r| r.as_array())
                    .map(|r| (j_f64(r.first()), j_f64(r.get(1))))
                    .unwrap_or((0.0, 0.0));
                if !(bid > 0.0 && ask >= bid) {
                    return;
                }
                let prev = self
                    .bbos
                    .read()
                    .get(&(VenueId::PopDex, canon.clone()))
                    .copied();
                let bbo = MarketBbo {
                    bid,
                    ask,
                    bid_size: bid_sz,
                    ask_size: ask_sz,
                    mark: prev.map(|p| p.mark).filter(|&m| m > 0.0).unwrap_or(0.5 * (bid + ask)),
                    funding_rate_hourly: prev.map(|p| p.funding_rate_hourly).unwrap_or(0.0),
                    ts_ms: now_ms(),
                };
                self.bbos
                    .write()
                    .insert((VenueId::PopDex, canon.clone()), bbo);
                let _ = tx.try_send(VenueEvent::BboUpdated {
                    venue: VenueId::PopDex,
                    symbol: canon,
                    bbo,
                });
            }
            "ticker" => {
                let vs = v
                    .get("arg")
                    .and_then(|a| a.get("symbol"))
                    .and_then(|s| s.as_str())
                    .unwrap_or("")
                    .to_uppercase();
                let Some(canon) = self.venue_to_canon.read().get(&vs).cloned() else {
                    return;
                };
                if let Some(data) = v.get("data") {
                    let fr = j_f64(data.get("fundingRate"));
                    let mark = j_f64(data.get("markPrice"));
                    let mut guard = self.bbos.write();
                    if let Some(b) = guard.get_mut(&(VenueId::PopDex, canon)) {
                        if mark > 0.0 {
                            b.mark = mark;
                        }
                        b.funding_rate_hourly = fr;
                    }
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
                    if exec_id.is_empty() || !self.deduper.lock().insert_if_new(exec_id.clone()) {
                        continue;
                    }
                    let vs = row
                        .get("symbol")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_uppercase();
                    let canon = self
                        .venue_to_canon
                        .read()
                        .get(&vs)
                        .cloned()
                        .unwrap_or_else(|| canonical_symbol(&vs));
                    let side = match row.get("side").and_then(|s| s.as_str()) {
                        Some("Buy") | Some("buy") => Side::Buy,
                        _ => Side::Sell,
                    };
                    let qty = j_f64(row.get("execQty"));
                    let price = j_f64(row.get("execPrice"));
                    if qty <= 0.0 || price <= 0.0 {
                        continue;
                    }
                    let fee_usd = row
                        .get("feeDetail")
                        .and_then(|f| f.as_array())
                        .map(|arr| arr.iter().map(|i| j_f64(i.get("fee"))).sum::<f64>())
                        .unwrap_or(0.0);
                    let is_maker = row
                        .get("tradeScope")
                        .and_then(|s| s.as_str())
                        .map(|s| s.eq_ignore_ascii_case("Maker"))
                        .unwrap_or(false);
                    let cloid = row
                        .get("clientOid")
                        .and_then(|x| x.as_str())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    let _ = tx
                        .send(VenueEvent::Fill(FillEvent {
                            venue: VenueId::PopDex,
                            symbol: canon,
                            trade_id: exec_id,
                            order_id: row
                                .get("orderId")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string(),
                            client_order_id: cloid,
                            side,
                            price,
                            qty,
                            fee_usd,
                            is_maker,
                            ts_ms: j_f64(row.get("updatedAt").or_else(|| row.get("createdAt"))) as i64,
                        }))
                        .await;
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
                    let status = row.get("status").and_then(|s| s.as_str()).unwrap_or("");
                    if !matches!(
                        status,
                        "FullyFilled" | "Cancelled" | "PartiallyFilledCancelled" | "Rejected"
                    ) {
                        continue;
                    }
                    let vs = row
                        .get("symbol")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_uppercase();
                    let canon = self
                        .venue_to_canon
                        .read()
                        .get(&vs)
                        .cloned()
                        .unwrap_or_else(|| canonical_symbol(&vs));
                    let filled_qty = row.get("filledQty").map(|v| j_f64(Some(v)).abs());
                    let _ = tx
                        .send(VenueEvent::OrderClosed {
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
                                .map(|s| s.trim().to_string())
                                .filter(|s| !s.is_empty()),
                            status: status.to_string(),
                            filled_qty,
                        })
                        .await;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod order_fill_tests {
    use super::*;

    #[test]
    fn popdex_order_terminal_and_fills_parser_validates_status_and_completeness() {
        let mut v2c = HashMap::new();
        v2c.insert("ETHUSDT".into(), "ETH".into());

        let canceled = json!({
            "code": "200",
            "data": {"orderId": "101", "status": "Cancelled", "filledQty": "0"}
        });
        assert_eq!(
            PopDexVenue::parse_order_terminal_check(&canceled, "101").unwrap(),
            0.0
        );

        let open = json!({
            "code": "200",
            "data": {"orderId": "102", "status": "NewAccept", "filledQty": "0"}
        });
        assert!(PopDexVenue::parse_order_terminal_check(&open, "102").is_err());

        let filled_order = json!({
            "code": "200",
            "data": {"orderId": "103", "status": "FullyFilled", "filledQty": "0.1"}
        });
        let exp = PopDexVenue::parse_order_terminal_check(&filled_order, "103").unwrap();
        assert!((exp - 0.1).abs() < 1e-9);

        let fills_body = json!({
            "code": "200",
            "data": [
                {
                    "execId": "ex-1",
                    "orderId": "103",
                    "symbol": "ETHUSDT",
                    "side": "Buy",
                    "execQty": "0.04",
                    "execPrice": "3000.0",
                    "tradeScope": "Maker",
                    "feeDetail": [{"fee": "0.01"}],
                    "updatedAt": 1700000000100i64
                },
                {
                    "execId": "ex-2",
                    "orderId": "103",
                    "symbol": "ETHUSDT",
                    "side": "Buy",
                    "execQty": "0.06",
                    "execPrice": "3001.0",
                    "tradeScope": "Maker",
                    "feeDetail": [{"fee": "0.02"}],
                    "updatedAt": 1700000000200i64
                }
            ]
        });
        let fills =
            PopDexVenue::parse_order_fills_rows(&fills_body, "ETH", "103", exp, &v2c).unwrap();
        assert_eq!(fills.len(), 2);
        assert_eq!(fills[0].trade_id, "ex-1");
        assert_eq!(fills[1].symbol, "ETH");
        assert!((fills[0].qty + fills[1].qty - 0.1).abs() < 1e-9);

        // Incomplete fills list must fail rather than silently dropping fills
        let partial = json!({
            "code": "200",
            "data": [{
                "execId": "ex-1",
                "orderId": "103",
                "symbol": "ETHUSDT",
                "side": "Buy",
                "execQty": "0.04",
                "execPrice": "3000.0"
            }]
        });
        assert!(PopDexVenue::parse_order_fills_rows(&partial, "ETH", "103", exp, &v2c).is_err());
    }
}
