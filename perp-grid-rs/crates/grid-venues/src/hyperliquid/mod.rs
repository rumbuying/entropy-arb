pub mod signer;

use crate::traits::{
    FillDeduper, GridVenue, PlaceLimitReq, PlaceNativeStopReq, SharedBbos, SharedSpecs,
    SlidingPacer, SubmitOutcome, VenueEvent,
};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use grid_core::{
    format_decimal_fixed, now_ms, quantize_hl_price, AccountSnapshot, Candle, ExchangeOrder,
    FillEvent, FundingEvent, InstrumentSpec, MarketBbo, MarketSnapshotMeta, OrderPolicy,
    PositionSnapshot, Side, VenueId,
};
use parking_lot::Mutex;
use reqwest::Client;
use serde_json::{json, Value};
use signer::{
    HlCancelAction, HlCancelByCloidAction, HlCancelByCloidItem, HlCancelItem, HlLimitTif,
    HlOrderAction, HlOrderTypeWire, HlOrderWire, HlSigner, HlTriggerSpec, HlUpdateLeverageAction,
};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};

pub const HL_MAINNET_REST: &str = "https://api.hyperliquid.xyz";
pub const HL_MAINNET_WS: &str = "wss://api.hyperliquid.xyz/ws";
pub const HL_TESTNET_REST: &str = "https://api.hyperliquid-testnet.xyz";
pub const HL_TESTNET_WS: &str = "wss://api.hyperliquid-testnet.xyz/ws";

pub struct HyperliquidVenue {
    http: Client,
    rest_url: String,
    ws_url: String,
    query_address: Option<String>,
    signer: Option<Arc<HlSigner>>,
    specs: SharedSpecs,
    bbos: SharedBbos,
    pacer: SlidingPacer,
    stream_ok: Arc<AtomicBool>,
    deduper: Arc<Mutex<FillDeduper>>,
}

impl HyperliquidVenue {
    pub fn new(
        is_mainnet: bool,
        account_address: Option<String>,
        private_key_hex: Option<&str>,
        specs: SharedSpecs,
        bbos: SharedBbos,
    ) -> Result<Self> {
        let signer = match private_key_hex {
            Some(pk) if !pk.trim().is_empty() => Some(Arc::new(HlSigner::from_hex(
                pk,
                account_address.as_deref(),
                is_mainnet,
            )?)),
            _ => None,
        };
        let query_address = account_address
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim().to_lowercase())
            .or_else(|| signer.as_ref().map(|s| s.query_address.clone()));

        let http = Client::builder()
            .pool_idle_timeout(Duration::from_secs(75))
            .tcp_keepalive(Duration::from_secs(20))
            .timeout(Duration::from_secs(10))
            .user_agent("perp-grid-rs/0.1")
            .build()?;

        Ok(Self {
            http,
            rest_url: if is_mainnet {
                HL_MAINNET_REST.into()
            } else {
                HL_TESTNET_REST.into()
            },
            ws_url: if is_mainnet {
                HL_MAINNET_WS.into()
            } else {
                HL_TESTNET_WS.into()
            },
            query_address,
            signer,
            specs,
            bbos,
            pacer: SlidingPacer::new(40, Duration::from_secs(10), Duration::from_millis(120)),
            stream_ok: Arc::new(AtomicBool::new(false)),
            deduper: Arc::new(Mutex::new(FillDeduper::new(4096))),
        })
    }

    async fn post_info(&self, payload: Value) -> Result<Value> {
        self.pacer.acquire().await;
        let resp = self
            .http
            .post(format!("{}/info", self.rest_url))
            .json(&payload)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status == 429 {
            self.pacer.note_cooldown(Duration::from_secs(15));
            return Err(anyhow!("HL /info rate limited (429)"));
        }
        if status != 200 {
            let txt = resp.text().await.unwrap_or_default();
            return Err(anyhow!("HL /info HTTP {status}: {txt}"));
        }
        Ok(resp.json().await?)
    }

    async fn post_exchange<T: serde::Serialize>(&self, action: T) -> Result<(u16, Value)> {
        let signer = self
            .signer
            .as_ref()
            .ok_or_else(|| anyhow!("HL signer not configured"))?;
        self.pacer.acquire().await;
        let env = signer.wrap_action(action)?;
        let resp = self
            .http
            .post(format!("{}/exchange", self.rest_url))
            .json(&env)
            .send()
            .await?;
        let status = resp.status().as_u16();
        if status == 429 {
            self.pacer.note_cooldown(Duration::from_secs(15));
            return Ok((429, json!({"error": "rate_limited"})));
        }
        let val: Value = resp.json().await.unwrap_or_else(|_| json!({}));
        Ok((status, val))
    }

    fn get_spec(&self, symbol: &str) -> Result<InstrumentSpec> {
        self.specs
            .read()
            .get(&(VenueId::Hyperliquid, symbol.to_string()))
            .cloned()
            .ok_or_else(|| anyhow!("HL market spec not loaded: {symbol}"))
    }
}

fn f64_val(v: Option<&Value>) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.parse::<f64>().unwrap_or(0.0),
        _ => 0.0,
    }
}

#[async_trait]
impl GridVenue for HyperliquidVenue {
    fn venue_id(&self) -> VenueId {
        VenueId::Hyperliquid
    }

    fn has_credentials(&self) -> bool {
        self.signer.is_some()
    }

    fn is_stream_healthy(&self) -> bool {
        self.stream_ok.load(Ordering::Relaxed)
    }

    async fn load_markets(&self) -> Result<Vec<InstrumentSpec>> {
        let val = self.post_info(json!({"type": "metaAndAssetCtxs"})).await?;
        let arr = val
            .as_array()
            .ok_or_else(|| anyhow!("HL metaAndAssetCtxs not array"))?;
        let universe = arr
            .first()
            .and_then(|m| m.get("universe"))
            .and_then(|u| u.as_array())
            .ok_or_else(|| anyhow!("HL meta missing universe"))?;
        let ctxs = arr.get(1).and_then(|c| c.as_array());

        let mut specs_out = Vec::new();
        let mut s_guard = self.specs.write();
        let mut b_guard = self.bbos.write();
        let ts = now_ms();

        for (idx, item) in universe.iter().enumerate() {
            if item.get("isDelisted").and_then(|v| v.as_bool()).unwrap_or(false) {
                continue;
            }
            let Some(name) = item.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let sz_dec = item
                .get("szDecimals")
                .and_then(|v| v.as_u64())
                .unwrap_or(3) as u32;
            let max_lev = item
                .get("maxLeverage")
                .and_then(|v| v.as_u64())
                .unwrap_or(20) as u32;
            let px_dec = 6u32.saturating_sub(sz_dec);
            let qty_step = 10f64.powi(-(sz_dec as i32));
            let tick = 10f64.powi(-(px_dec as i32));
            let spec = InstrumentSpec {
                venue: VenueId::Hyperliquid,
                symbol: name.to_string(),
                base_asset: name.to_string(),
                quote_asset: "USDC".into(),
                tick_size: tick,
                qty_step,
                price_decimals: px_dec,
                size_decimals: sz_dec,
                min_qty: qty_step,
                min_notional: 10.5,
                max_leverage: max_lev,
                maker_fee_bps: 1.0,
                taker_fee_bps: 3.5,
                market_id: idx as i64,
            };
            s_guard.insert((VenueId::Hyperliquid, name.to_string()), spec.clone());
            specs_out.push(spec);

            if let Some(ctx) = ctxs.and_then(|c| c.get(idx)) {
                let mark = f64_val(ctx.get("markPx").or_else(|| ctx.get("midPx")));
                if mark > 0.0 {
                    b_guard.insert(
                        (VenueId::Hyperliquid, name.to_string()),
                        MarketBbo {
                            bid: mark,
                            ask: mark,
                            mark,
                            ts_ms: ts,
                        },
                    );
                }
            }
        }
        Ok(specs_out)
    }

    async fn fetch_bbo(&self, symbol: &str) -> Result<MarketBbo> {
        if let Some(cached) = self
            .bbos
            .read()
            .get(&(VenueId::Hyperliquid, symbol.to_string()))
        {
            if now_ms() - cached.ts_ms < 2_500 && cached.bid > 0.0 && cached.ask > 0.0 {
                return Ok(*cached);
            }
        }
        let book = self
            .post_info(json!({"type": "l2Book", "coin": symbol}))
            .await?;
        let levels = book
            .get("levels")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow!("HL l2Book invalid"))?;
        let bid = levels
            .first()
            .and_then(|a| a.as_array())
            .and_then(|a| a.first())
            .map(|l| f64_val(l.get("px")))
            .unwrap_or(0.0);
        let ask = levels
            .get(1)
            .and_then(|a| a.as_array())
            .and_then(|a| a.first())
            .map(|l| f64_val(l.get("px")))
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
                .insert((VenueId::Hyperliquid, symbol.to_string()), bbo);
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
        let start_ms = end_ms - (limit.max(10) as i64) * bar_ms;
        let data = self
            .post_info(json!({
                "type": "candleSnapshot",
                "req": {
                    "coin": symbol,
                    "interval": interval,
                    "startTime": start_ms,
                    "endTime": end_ms
                }
            }))
            .await?;
        let mut out = Vec::new();
        if let Some(arr) = data.as_array() {
            for r in arr {
                let ts_ms = r.get("t").and_then(|v| v.as_i64()).unwrap_or(0);
                let o = f64_val(r.get("o"));
                let h = f64_val(r.get("h"));
                let l = f64_val(r.get("l"));
                let c = f64_val(r.get("c"));
                let v = f64_val(r.get("v"));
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
        let data = self.post_info(json!({"type": "metaAndAssetCtxs"})).await?;
        let arr = data
            .as_array()
            .ok_or_else(|| anyhow!("HL metaAndAssetCtxs invalid"))?;
        if arr.len() < 2 {
            return Ok(Vec::new());
        }
        let universe = arr[0]
            .get("universe")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let ctxs = arr[1].as_array().cloned().unwrap_or_default();
        let specs_guard = self.specs.read();
        let ts = now_ms();
        let mut out = Vec::new();
        for (u, ctx) in universe.iter().zip(ctxs.iter()) {
            let Some(sym) = u.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let mark = f64_val(ctx.get("markPx"));
            if mark <= 0.0 {
                continue;
            }
            let prev = f64_val(ctx.get("prevDayPx"));
            let chg = if prev > 0.0 {
                (mark - prev) / prev * 100.0
            } else {
                0.0
            };
            let vol = f64_val(ctx.get("dayNtlVlm"));
            // HL funding is hourly rate -> APR% = rate * 24 * 365 * 100
            let funding_apr = f64_val(ctx.get("funding")) * 24.0 * 365.0 * 100.0;
            let (maker_bps, min_ntl) = specs_guard
                .get(&(VenueId::Hyperliquid, sym.to_string()))
                .map(|s| (s.maker_fee_bps, s.min_notional))
                .unwrap_or((1.0, 10.5));
            out.push(MarketSnapshotMeta {
                venue: VenueId::Hyperliquid,
                symbol: sym.to_string(),
                mark_price: mark,
                change_24h_pct: chg,
                volume_24h_usd: vol,
                funding_apr_pct: funding_apr,
                maker_fee_bps: maker_bps,
                min_notional: min_ntl,
                ts_ms: ts,
            });
        }
        Ok(out)
    }

    async fn fetch_account_snapshot(&self) -> Result<AccountSnapshot> {
        let user = self
            .query_address
            .as_deref()
            .ok_or_else(|| anyhow!("HL account address not configured"))?;
        let (ch_res, spot_res) = tokio::join!(
            self.post_info(json!({"type": "clearinghouseState", "user": user})),
            self.post_info(json!({"type": "spotClearinghouseState", "user": user})),
        );
        let ch = ch_res?;
        let spot = spot_res?;

        let ms = ch.get("marginSummary").cloned().unwrap_or_else(|| json!({}));
        let ch_eq = f64_val(ms.get("accountValue"));
        let margin_used = f64_val(ms.get("totalMarginUsed"));
        let withdrawable = f64_val(ch.get("withdrawable"));

        // Exact Hyperliquid Unified Account formula (matches perp-arb-rs commit 7d3149a):
        // On unified accounts, `spot.total` ALREADY equals complete real-time equity
        // (cash + margin + live uPnL + funding), while `ch_eq` also reflects `marginUsed + uPnL`.
        let mut spot_usdc_total = 0.0;
        let mut spot_usdc_hold = 0.0;
        if let Some(bals) = spot.get("balances").and_then(|v| v.as_array()) {
            for b in bals {
                if b.get("coin").and_then(|v| v.as_str()) == Some("USDC") {
                    spot_usdc_total = f64_val(b.get("total"));
                    spot_usdc_hold = f64_val(b.get("hold"));
                    break;
                }
            }
        }
        let (equity, free_margin) = compute_hl_unified_equity(
            ch_eq,
            margin_used,
            withdrawable,
            spot_usdc_total,
            spot_usdc_hold,
        );

        let mut positions = HashMap::new();
        if let Some(arr) = ch.get("assetPositions").and_then(|v| v.as_array()) {
            for row in arr {
                let Some(pos) = row.get("position") else {
                    continue;
                };
                let Some(coin) = pos.get("coin").and_then(|v| v.as_str()) else {
                    continue;
                };
                let qty = f64_val(pos.get("szi"));
                if qty.abs() < 1e-12 {
                    continue;
                }
                let entry = f64_val(pos.get("entryPx"));
                let pos_val = f64_val(pos.get("positionValue"));
                let mark = if qty.abs() > 0.0 && pos_val > 0.0 {
                    pos_val / qty.abs()
                } else {
                    entry
                };
                let upnl = f64_val(pos.get("unrealizedPnl"));
                let liq = pos
                    .get("liquidationPx")
                    .map(|v| f64_val(Some(v)))
                    .filter(|&p| p > 0.0);
                let lev = pos
                    .get("leverage")
                    .and_then(|l| l.get("value"))
                    .map(|v| f64_val(Some(v)))
                    .filter(|&l| l > 0.0);
                positions.insert(
                    coin.to_string(),
                    PositionSnapshot {
                        symbol: coin.to_string(),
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

        Ok(AccountSnapshot {
            venue: VenueId::Hyperliquid,
            equity_usd: equity,
            free_margin_usd: free_margin,
            margin_used_usd: margin_used,
            positions,
            ts_ms: now_ms(),
        })
    }

    async fn fetch_open_orders(&self, symbol: Option<&str>) -> Result<Vec<ExchangeOrder>> {
        let user = self
            .query_address
            .as_deref()
            .ok_or_else(|| anyhow!("HL account address not configured"))?;
        let val = self
            .post_info(json!({"type": "frontendOpenOrders", "user": user}))
            .await?;
        let arr = val.as_array().cloned().unwrap_or_default();
        let mut out = Vec::new();
        for row in arr {
            let sym = row
                .get("coin")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            if let Some(target) = symbol {
                if sym != target {
                    continue;
                }
            }
            let oid = row
                .get("oid")
                .and_then(|v| v.as_u64())
                .map(|n| n.to_string())
                .unwrap_or_default();
            let cloid = row
                .get("cloid")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let side = match row.get("side").and_then(|v| v.as_str()) {
                Some("B") => Side::Buy,
                _ => Side::Sell,
            };
            let is_trigger = row
                .get("isTrigger")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let trig_px = row
                .get("triggerPx")
                .map(|v| f64_val(Some(v)))
                .filter(|&p| p > 0.0);
            let px = f64_val(row.get("limitPx"));
            let orig_sz = f64_val(row.get("origSz").or_else(|| row.get("sz"))).abs();
            let rem_sz = f64_val(row.get("sz")).abs();
            let filled = (orig_sz - rem_sz).max(0.0);
            let reduce_only = row
                .get("reduceOnly")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let ts = row
                .get("timestamp")
                .and_then(|v| v.as_i64())
                .unwrap_or_else(now_ms);
            out.push(ExchangeOrder {
                venue: VenueId::Hyperliquid,
                symbol: sym,
                order_id: oid,
                client_order_id: cloid,
                side,
                price: if is_trigger {
                    trig_px.unwrap_or(px)
                } else {
                    px
                },
                qty: orig_sz,
                filled_qty: filled,
                reduce_only,
                is_stop: is_trigger,
                trigger_price: trig_px,
                status: "open".into(),
                ts_ms: ts,
            });
        }
        Ok(out)
    }

    async fn fetch_funding_payments(
        &self,
        symbol: Option<&str>,
        since_ms: i64,
    ) -> Result<Vec<FundingEvent>> {
        let Some(user) = self.query_address.as_deref() else {
            return Ok(Vec::new());
        };
        let val = self
            .post_info(json!({
                "type": "userFunding",
                "user": user,
                "startTime": since_ms.max(0)
            }))
            .await?;
        let mut out = Vec::new();
        if let Some(arr) = val.as_array() {
            for row in arr {
                let ts = row.get("time").and_then(|v| v.as_i64()).unwrap_or(0);
                let delta = row.get("delta").unwrap_or(row);
                let coin = delta
                    .get("coin")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default();
                if let Some(target) = symbol {
                    if coin != target {
                        continue;
                    }
                }
                let usdc = f64_val(delta.get("usdc"));
                out.push(FundingEvent {
                    venue: VenueId::Hyperliquid,
                    symbol: coin.to_string(),
                    payment_id: format!("hl:{coin}:{ts}"),
                    amount_usd: usdc,
                    ts_ms: ts,
                });
            }
        }
        Ok(out)
    }

    async fn set_leverage(&self, symbol: &str, leverage: u32) -> Result<()> {
        let spec = self.get_spec(symbol)?;
        let action = HlUpdateLeverageAction {
            kind: "updateLeverage",
            asset: spec.market_id as u32,
            is_cross: true,
            leverage,
        };
        let (status, val) = self.post_exchange(action).await?;
        if status != 200 {
            return Err(anyhow!("HL updateLeverage HTTP {status}: {val}"));
        }
        Ok(())
    }

    async fn place_limit(&self, req: PlaceLimitReq) -> SubmitOutcome {
        let spec = match self.get_spec(&req.symbol) {
            Ok(s) => s,
            Err(e) => return SubmitOutcome::err(req.client_order_id, e.to_string()),
        };
        let px = quantize_hl_price(req.price, spec.size_decimals);
        let px_str = format_decimal_fixed(px, spec.price_decimals);
        let sz_str = format_decimal_fixed(req.qty, spec.size_decimals);
        let tif = if req.is_ioc {
            "Ioc"
        } else {
            match req.policy {
                OrderPolicy::PostOnly => "Alo",
                OrderPolicy::Gtc => "Gtc",
            }
        };
        let cloid_opt = if req.client_order_id.starts_with("0x") && req.client_order_id.len() == 34
        {
            Some(req.client_order_id.clone())
        } else {
            None
        };
        let action = HlOrderAction {
            kind: "order",
            orders: vec![HlOrderWire {
                a: spec.market_id as u32,
                b: req.side == Side::Buy,
                p: px_str,
                s: sz_str,
                r: req.reduce_only,
                t: HlOrderTypeWire::Limit {
                    limit: HlLimitTif { tif: tif.into() },
                },
                c: cloid_opt,
            }],
            grouping: "na",
        };
        match self.post_exchange(action).await {
            Ok((429, _)) => SubmitOutcome::rate_limit(req.client_order_id, "hl_429"),
            Ok((200, val)) => parse_hl_submit_ack(&val, req.client_order_id),
            Ok((code, val)) => {
                SubmitOutcome::err(req.client_order_id, format!("HL HTTP {code}: {val}"))
            }
            Err(e) => SubmitOutcome::err(req.client_order_id, e.to_string()),
        }
    }

    async fn place_native_stop(&self, req: PlaceNativeStopReq) -> SubmitOutcome {
        let spec = match self.get_spec(&req.symbol) {
            Ok(s) => s,
            Err(e) => return SubmitOutcome::err(req.client_order_id, e.to_string()),
        };
        let trig = quantize_hl_price(req.trigger_price, spec.size_decimals);
        // Market stop uses 3% slippage limit protective price
        let limit_raw = match req.side {
            Side::Sell => trig * 0.97,
            Side::Buy => trig * 1.03,
        };
        let limit_px = quantize_hl_price(limit_raw, spec.size_decimals);
        let cloid_opt = if req.client_order_id.starts_with("0x") && req.client_order_id.len() == 34
        {
            Some(req.client_order_id.clone())
        } else {
            None
        };
        let action = HlOrderAction {
            kind: "order",
            orders: vec![HlOrderWire {
                a: spec.market_id as u32,
                b: req.side == Side::Buy,
                p: format_decimal_fixed(limit_px, spec.price_decimals),
                s: format_decimal_fixed(req.qty, spec.size_decimals),
                r: true,
                t: HlOrderTypeWire::Trigger {
                    trigger: HlTriggerSpec {
                        is_market: true,
                        trigger_px: format_decimal_fixed(trig, spec.price_decimals),
                        tpsl: "sl".into(),
                    },
                },
                c: cloid_opt,
            }],
            grouping: "na",
        };
        match self.post_exchange(action).await {
            Ok((429, _)) => SubmitOutcome::rate_limit(req.client_order_id, "hl_429"),
            Ok((200, val)) => parse_hl_submit_ack(&val, req.client_order_id),
            Ok((code, val)) => {
                SubmitOutcome::err(req.client_order_id, format!("HL stop HTTP {code}: {val}"))
            }
            Err(e) => SubmitOutcome::err(req.client_order_id, e.to_string()),
        }
    }

    async fn cancel_order(
        &self,
        symbol: &str,
        order_id: &str,
        client_order_id: Option<&str>,
    ) -> Result<()> {
        let spec = self.get_spec(symbol)?;
        if let Ok(oid) = order_id.parse::<u64>() {
            let action = HlCancelAction {
                kind: "cancel",
                cancels: vec![HlCancelItem {
                    a: spec.market_id as u32,
                    o: oid,
                }],
            };
            let (status, val) = self.post_exchange(action).await?;
            if status != 200 {
                return Err(anyhow!("HL cancel HTTP {status}: {val}"));
            }
            return Ok(());
        }
        if let Some(cloid) = client_order_id {
            let action = HlCancelByCloidAction {
                kind: "cancelByCloid",
                cancels: vec![HlCancelByCloidItem {
                    asset: spec.market_id as u32,
                    cloid: cloid.to_string(),
                }],
            };
            let (status, val) = self.post_exchange(action).await?;
            if status != 200 {
                return Err(anyhow!("HL cancelByCloid HTTP {status}: {val}"));
            }
            return Ok(());
        }
        Err(anyhow!("HL cancel requires numeric oid or cloid"))
    }

    async fn cancel_all(&self, symbol: Option<&str>) -> Result<()> {
        let open = self.fetch_open_orders(symbol).await?;
        let mut cancels = Vec::new();
        for o in open {
            if let (Ok(spec), Ok(oid)) = (self.get_spec(&o.symbol), o.order_id.parse::<u64>()) {
                cancels.push(HlCancelItem {
                    a: spec.market_id as u32,
                    o: oid,
                });
            }
        }
        if cancels.is_empty() {
            return Ok(());
        }
        let action = HlCancelAction {
            kind: "cancel",
            cancels,
        };
        let (status, val) = self.post_exchange(action).await?;
        if status != 200 {
            return Err(anyhow!("HL cancel_all HTTP {status}: {val}"));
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
                        let sub = json!({"method": "subscribe", "subscription": {"type": "l2Book", "coin": sym}});
                        let _ = write.send(Message::Text(sub.to_string().into())).await;
                    }
                    if let Some(user) = self.query_address.as_deref() {
                        let sub_fills = json!({"method": "subscribe", "subscription": {"type": "userFills", "user": user}});
                        let sub_orders = json!({"method": "subscribe", "subscription": {"type": "orderUpdates", "user": user}});
                        let _ = write.send(Message::Text(sub_fills.to_string().into())).await;
                        let _ = write.send(Message::Text(sub_orders.to_string().into())).await;
                    }
                    self.stream_ok.store(true, Ordering::Relaxed);
                    let _ = tx.send(VenueEvent::StreamUp(VenueId::Hyperliquid)).await;
                    info!("[hyperliquid] WS connected ({} symbols)", symbols.len());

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
                                let p = json!({"method": "ping"});
                                if write.send(Message::Text(p.to_string().into())).await.is_err() {
                                    break;
                                }
                            }
                            msg = read.next() => {
                                match msg {
                                    Some(Ok(Message::Text(txt))) => {
                                        if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                                            self.handle_ws_msg(&val, &tx).await;
                                        }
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
                            venue: VenueId::Hyperliquid,
                            reason: "ws_disconnected".into(),
                        })
                        .await;
                }
                Err(e) => {
                    warn!("[hyperliquid] WS connect error: {e}; retrying in {:?}", backoff);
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

impl HyperliquidVenue {
    async fn handle_ws_msg(&self, val: &Value, tx: &mpsc::Sender<VenueEvent>) {
        let ch = val.get("channel").and_then(|v| v.as_str()).unwrap_or("");
        let data = match val.get("data") {
            Some(d) => d,
            None => return,
        };
        match ch {
            "l2Book" => {
                let Some(coin) = data.get("coin").and_then(|v| v.as_str()) else {
                    return;
                };
                let Some(levels) = data.get("levels").and_then(|v| v.as_array()) else {
                    return;
                };
                let bid = levels
                    .first()
                    .and_then(|a| a.as_array())
                    .and_then(|a| a.first())
                    .map(|l| f64_val(l.get("px")))
                    .unwrap_or(0.0);
                let ask = levels
                    .get(1)
                    .and_then(|a| a.as_array())
                    .and_then(|a| a.first())
                    .map(|l| f64_val(l.get("px")))
                    .unwrap_or(0.0);
                if bid > 0.0 && ask > 0.0 {
                    let bbo = MarketBbo {
                        bid,
                        ask,
                        mark: (bid + ask) * 0.5,
                        ts_ms: now_ms(),
                    };
                    self.bbos
                        .write()
                        .insert((VenueId::Hyperliquid, coin.to_string()), bbo);
                    let _ = tx.try_send(VenueEvent::BboUpdated {
                        venue: VenueId::Hyperliquid,
                        symbol: coin.to_string(),
                        bbo,
                    });
                }
            }
            "userFills" => {
                // Skip initial historical snapshot dump to prevent replaying old fills as new triggers
                if data
                    .get("isSnapshot")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false)
                {
                    return;
                }
                let Some(fills) = data.get("fills").and_then(|v| v.as_array()) else {
                    return;
                };
                for f in fills {
                    let coin = f
                        .get("coin")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let tid = f
                        .get("tid")
                        .and_then(|v| v.as_u64())
                        .map(|n| n.to_string())
                        .unwrap_or_default();
                    let oid = f
                        .get("oid")
                        .and_then(|v| v.as_u64())
                        .map(|n| n.to_string())
                        .unwrap_or_default();
                    if coin.is_empty() || tid.is_empty() {
                        continue;
                    }
                    if !self
                        .deduper
                        .lock()
                        .insert_if_new(format!("hl:{coin}:{oid}:{tid}"))
                    {
                        continue;
                    }
                    let side = match f.get("side").and_then(|v| v.as_str()) {
                        Some("B") => Side::Buy,
                        _ => Side::Sell,
                    };
                    let qty = f64_val(f.get("sz")).abs();
                    let px = f64_val(f.get("px"));
                    let fee = f64_val(f.get("fee"));
                    let crossed = f.get("crossed").and_then(|v| v.as_bool()).unwrap_or(false);
                    let cloid = f
                        .get("cloid")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    let ts = f
                        .get("time")
                        .and_then(|v| v.as_i64())
                        .unwrap_or_else(now_ms);
                    if qty <= 0.0 || px <= 0.0 {
                        continue;
                    }
                    let _ = tx
                        .send(VenueEvent::Fill(FillEvent {
                            venue: VenueId::Hyperliquid,
                            symbol: coin,
                            fill_id: tid,
                            order_id: oid,
                            client_order_id: cloid,
                            side,
                            price: px,
                            qty,
                            fee_usd: fee,
                            is_maker: !crossed,
                            ts_ms: ts,
                        }))
                        .await;
                }
            }
            "orderUpdates" => {
                if let Some(arr) = data.as_array() {
                    for item in arr {
                        let status = item
                            .get("status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if matches!(status, "filled" | "canceled" | "rejected" | "marginCanceled") {
                            let ord = item.get("order").unwrap_or(item);
                            let coin = ord
                                .get("coin")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_string();
                            let oid = ord
                                .get("oid")
                                .and_then(|v| v.as_u64())
                                .map(|n| n.to_string())
                                .unwrap_or_default();
                            let cloid = ord
                                .get("cloid")
                                .and_then(|v| v.as_str())
                                .map(|s| s.to_string());
                            if !coin.is_empty() && !oid.is_empty() {
                                let _ = tx
                                    .send(VenueEvent::OrderClosed {
                                        venue: VenueId::Hyperliquid,
                                        symbol: coin,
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
            _ => {}
        }
    }
}

fn parse_hl_submit_ack(val: &Value, cloid: String) -> SubmitOutcome {
    if val.get("status").and_then(|v| v.as_str()) != Some("ok") {
        return SubmitOutcome::err(cloid, format!("HL error: {val}"));
    }
    let Some(st) = val
        .get("response")
        .and_then(|r| r.get("data"))
        .and_then(|d| d.get("statuses"))
        .and_then(|s| s.as_array())
        .and_then(|a| a.first())
    else {
        return SubmitOutcome::err(cloid, format!("HL empty status: {val}"));
    };
    if let Some(err) = st.get("error").and_then(|v| v.as_str()) {
        if err.to_ascii_lowercase().contains("post only")
            || err.to_ascii_lowercase().contains("immediately match")
        {
            return SubmitOutcome::post_only_cross(cloid);
        }
        return SubmitOutcome::err(cloid, err);
    }
    if let Some(resting) = st.get("resting") {
        let oid = resting
            .get("oid")
            .and_then(|v| v.as_u64())
            .map(|n| n.to_string())
            .unwrap_or_default();
        return SubmitOutcome::ok(oid, cloid);
    }
    if let Some(filled) = st.get("filled") {
        let oid = filled
            .get("oid")
            .and_then(|v| v.as_u64())
            .map(|n| n.to_string())
            .unwrap_or_default();
        let mut out = SubmitOutcome::ok(oid, cloid);
        out.filled_qty = f64_val(filled.get("totalSz"));
        let px = f64_val(filled.get("avgPx"));
        if px > 0.0 {
            out.avg_px = Some(px);
        }
        return out;
    }
    SubmitOutcome::err(cloid, format!("HL unrecognized status: {st}"))
}

/// Exact Hyperliquid Unified vs Legacy account equity calculator (aligned with perp-arb-rs commit 7d3149a).
///
/// Verified empirically on live HL Unified Accounts (to 6 decimal places):
///   - `spot_usdc_total` ALREADY equals complete real-time unified equity (cash + margin + live uPnL + funding).
///   - `spot_usdc_hold` equals `totalMarginUsed` (plus any spot order holds).
///   - `ch_eq` (`clearinghouseState.marginSummary.accountValue`) ALSO reflects `marginUsed + uPnL`,
///     so `ch_eq + (spot_usdc_total - spot_usdc_hold)` double-counts perp uPnL and falsely deducts margin growth.
///   - Legacy non-unified accounts have `spot_usdc_total == 0.0`, falling back to `ch_eq`.
pub(crate) fn compute_hl_unified_equity(
    ch_eq: f64,
    margin_used: f64,
    withdrawable: f64,
    spot_usdc_total: f64,
    spot_usdc_hold: f64,
) -> (f64, f64) {
    if spot_usdc_total > 1e-6 {
        let equity = spot_usdc_total;
        let held = spot_usdc_hold.max(margin_used);
        let free_margin = withdrawable.max((equity - held).max(0.0));
        (equity, free_margin)
    } else {
        let equity = ch_eq;
        let free_margin = withdrawable.max((equity - margin_used).max(0.0));
        (equity, free_margin)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hl_unified_equity_does_not_double_count_upnl_or_margin() {
        // Real live HL Unified Account snapshot (hl-grid holding -0.26 ZEC @ 3x cross, uPnL = -14.164255):
        // spot.total = 185.532505 (already includes live uPnL & funding), spot.hold = 71.708866, ch_eq = 60.764867.
        let (eq, free) = compute_hl_unified_equity(60.764867, 71.708866, 0.0, 185.532505, 71.708866);
        assert!((eq - 185.532505).abs() < 1e-6);
        assert!((free - (185.532505 - 71.708866)).abs() < 1e-6);
    }

    #[test]
    fn test_hl_unified_equity_legacy_fallback() {
        let (eq, free) = compute_hl_unified_equity(320.5, 80.0, 240.5, 0.0, 0.0);
        assert!((eq - 320.5).abs() < 1e-6);
        assert!((free - 240.5).abs() < 1e-6);
    }
}
