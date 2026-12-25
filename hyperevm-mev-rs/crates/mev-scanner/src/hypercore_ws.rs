use chrono::Utc;
use futures_util::{SinkExt, StreamExt};
use mev_core::arb::{BboQuote, L2BookSnapshot, L2Level};
use mev_core::config::PrecompileConfig;
use parking_lot::RwLock;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

#[derive(Debug, Default)]
pub struct HyperCoreFeedState {
    /// Keyed by `(symbol, quote)`, e.g. `("HYPE", "USDC")`, `("UBTC", "USDC")`, `("USDT0", "USDC")`
    pub bbo_by_pair: HashMap<(String, String), BboQuote>,
    /// Real-time 20-level L2 depth keyed by `(symbol, quote)` for exact cross-layer sweep sizing.
    pub l2_by_pair: HashMap<(String, String), L2BookSnapshot>,
    /// Pairs that have received a Spot feed (Spot takes precedence over Perp; Perp-only pairs
    /// such as Base `BTC`/`ETH` still update continuously on every tick!).
    pub spot_pairs: HashSet<(String, String)>,
    pub msg_count: u64,
    pub last_msg_ts_ms: i64,
}

/// Connects to HyperCore L1 WebSocket (`wss://api.hyperliquid.xyz/ws`, 6-8ms RTT from Tokyo)
/// using a hybrid `bbo` + `l2Book` subscription:
/// - `bbo` pushes every top-of-book `(px, sz)` change at sub-100ms latency (~1,800 msgs/min)
///   and patches L1 of the cached book in real time.
/// - `l2Book` continuously refreshes the full 20-level depth behind L1 so cross-layer sweeps
///   stay both real-time fresh AND depth-accurate.
pub fn spawn_hypercore_ws(
    ws_url: String,
    precompiles: Vec<PrecompileConfig>,
    state: Arc<RwLock<HyperCoreFeedState>>,
) -> tokio::task::JoinHandle<()> {
    // Map ws_coin (e.g. "HYPE", "@107", "@142") -> (symbol, quote, is_spot)
    let mut coin_map: HashMap<String, (String, String, bool)> = HashMap::new();
    for pc in &precompiles {
        coin_map.insert(
            pc.ws_coin.clone(),
            (pc.symbol.clone(), pc.quote.clone(), pc.kind == "spot"),
        );
    }

    tokio::spawn(async move {
        loop {
            info!(url = %ws_url, coins = coin_map.len(), "connecting HyperCore L1 WebSocket (hybrid bbo+l2Book)...");
            match tokio_tungstenite::connect_async(&ws_url).await {
                Ok((ws_stream, _)) => {
                    info!("HyperCore WS connected (hybrid bbo + l2Book depth active)");
                    let (mut write, mut read) = ws_stream.split();

                    for coin in coin_map.keys() {
                        for ch_type in ["bbo", "l2Book"] {
                            let sub = json!({
                                "method": "subscribe",
                                "subscription": { "type": ch_type, "coin": coin }
                            });
                            if let Err(e) = write.send(Message::Text(sub.to_string())).await {
                                warn!(coin = %coin, channel = ch_type, "HyperCore WS subscribe send error: {}", e);
                                break;
                            }
                        }
                    }

                    let mut ping_iv = tokio::time::interval(Duration::from_secs(25));
                    ping_iv.tick().await;

                    loop {
                        tokio::select! {
                            _ = ping_iv.tick() => {
                                let ping = json!({"method": "ping"});
                                if let Err(e) = write.send(Message::Text(ping.to_string())).await {
                                    warn!("HyperCore WS ping failed: {}", e);
                                    break;
                                }
                            }
                            maybe_msg = read.next() => {
                                match maybe_msg {
                                    Some(Ok(Message::Text(txt))) => {
                                        handle_hc_msg(&txt, &coin_map, &state);
                                    }
                                    Some(Ok(Message::Ping(p))) => {
                                        let _ = write.send(Message::Pong(p)).await;
                                    }
                                    Some(Ok(Message::Close(_))) | None => {
                                        warn!("HyperCore WS closed, reconnecting...");
                                        break;
                                    }
                                    Some(Err(e)) => {
                                        warn!("HyperCore WS read error: {}, reconnecting...", e);
                                        break;
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    warn!("HyperCore WS connect failed: {}", e);
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    })
}

fn parse_l2_side(arr: &Value) -> Vec<L2Level> {
    arr.as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|x| {
                    let px = x.get("px")?.as_str()?.parse::<f64>().ok()?;
                    let sz = x.get("sz")?.as_str()?.parse::<f64>().ok()?;
                    if px > 0.0 && sz > 0.0 && px.is_finite() && sz.is_finite() {
                        Some(L2Level { px, sz })
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Patches an existing 20-level L2 book with a fresher live `bbo` top-of-book `(px, sz)`,
/// keeping only deeper non-crossed levels (`bid.px < new_bid.px`, `ask.px > new_ask.px`).
fn apply_bbo_patch(
    existing: Option<&L2BookSnapshot>,
    top_bid: L2Level,
    top_ask: L2Level,
    ts_ms: i64,
) -> L2BookSnapshot {
    let mut bids = Vec::with_capacity(20);
    let mut asks = Vec::with_capacity(20);
    bids.push(top_bid);
    asks.push(top_ask);
    if let Some(prev) = existing {
        for lvl in &prev.bids {
            if lvl.px < top_bid.px && bids.len() < 20 {
                bids.push(*lvl);
            }
        }
        for lvl in &prev.asks {
            if lvl.px > top_ask.px && asks.len() < 20 {
                asks.push(*lvl);
            }
        }
    }
    L2BookSnapshot { bids, asks, ts_ms }
}

enum ParsedHcFrame {
    L2(BboQuote, L2BookSnapshot),
    Bbo(BboQuote, Option<(L2Level, L2Level)>),
}

fn handle_hc_msg(
    txt: &str,
    coin_map: &HashMap<String, (String, String, bool)>,
    state: &Arc<RwLock<HyperCoreFeedState>>,
) {
    let Ok(v) = serde_json::from_str::<Value>(txt) else {
        return;
    };
    let channel = v.get("channel").and_then(|c| c.as_str()).unwrap_or("");
    let Some(data) = v.get("data") else {
        return;
    };
    let Some(coin) = data.get("coin").and_then(|c| c.as_str()) else {
        return;
    };
    let Some((sym, quote, is_spot)) = coin_map.get(coin) else {
        return;
    };
    let ts_ms = data
        .get("time")
        .and_then(|t| t.as_i64())
        .unwrap_or_else(|| Utc::now().timestamp_millis());

    let parsed = match channel {
        "l2Book" => {
            let Some(levels) = data.get("levels").and_then(|l| l.as_array()) else {
                return;
            };
            if levels.len() < 2 {
                return;
            }
            let bids = parse_l2_side(&levels[0]);
            let asks = parse_l2_side(&levels[1]);
            let book = L2BookSnapshot { bids, asks, ts_ms };
            let Some(bbo) = book.bbo() else {
                return;
            };
            ParsedHcFrame::L2(bbo, book)
        }
        "bbo" => {
            let Some(bbo_arr) = data.get("bbo").and_then(|b| b.as_array()) else {
                return;
            };
            if bbo_arr.len() < 2 {
                return;
            }
            let bid = bbo_arr[0]
                .get("px")
                .and_then(|p| p.as_str())
                .and_then(|s| s.parse::<f64>().ok());
            let ask = bbo_arr[1]
                .get("px")
                .and_then(|p| p.as_str())
                .and_then(|s| s.parse::<f64>().ok());
            let (Some(bid), Some(ask)) = (bid, ask) else {
                return;
            };
            let q = BboQuote { bid, ask, ts_ms };
            if !q.is_valid() {
                return;
            }
            let bid_sz = bbo_arr[0]
                .get("sz")
                .and_then(|p| p.as_str())
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|&x| x > 0.0 && x.is_finite());
            let ask_sz = bbo_arr[1]
                .get("sz")
                .and_then(|p| p.as_str())
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|&x| x > 0.0 && x.is_finite());
            let top_lvls = match (bid_sz, ask_sz) {
                (Some(bs), Some(as_)) => {
                    Some((L2Level { px: bid, sz: bs }, L2Level { px: ask, sz: as_ }))
                }
                _ => None,
            };
            ParsedHcFrame::Bbo(q, top_lvls)
        }
        _ => return,
    };

    let mut g = state.write();
    g.msg_count += 1;
    g.last_msg_ts_ms = Utc::now().timestamp_millis();

    let update_key = |g: &mut HyperCoreFeedState, key: (String, String), frame: &ParsedHcFrame| {
        match frame {
            ParsedHcFrame::L2(q, book) => {
                g.bbo_by_pair.insert(key.clone(), *q);
                g.l2_by_pair.insert(key, book.clone());
            }
            ParsedHcFrame::Bbo(q, top_lvls) => {
                g.bbo_by_pair.insert(key.clone(), *q);
                if let Some((tb, ta)) = top_lvls {
                    let patched = apply_bbo_patch(g.l2_by_pair.get(&key), *tb, *ta, q.ts_ms);
                    g.l2_by_pair.insert(key, patched);
                }
            }
        }
    };

    // Prefer Spot over Perp when both share the same `(sym, quote)` key (e.g. `@107` vs `HYPE`),
    // while ensuring Perp-only feeds (all Base price-shock feeds!) continuously update on every tick!
    let key = (sym.clone(), quote.clone());
    if *is_spot {
        g.spot_pairs.insert(key.clone());
        update_key(&mut g, key, &parsed);
    } else if !g.spot_pairs.contains(&key) {
        update_key(&mut g, key, &parsed);
    }
    if !*is_spot {
        let perp_key = (format!("{}_PERP", sym), quote.clone());
        update_key(&mut g, perp_key, &parsed);
    }
    let (bid, ask) = match &parsed {
        ParsedHcFrame::L2(q, _) | ParsedHcFrame::Bbo(q, _) => (q.bid, q.ask),
    };
    debug!(coin = coin, bid = bid, ask = ask, "HC L2/BBO updated");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_apply_bbo_patch_keeps_deeper_non_crossed_levels() {
        let prev = L2BookSnapshot {
            bids: vec![
                L2Level { px: 66.0, sz: 10.0 },
                L2Level { px: 65.9, sz: 20.0 },
                L2Level { px: 65.8, sz: 30.0 },
            ],
            asks: vec![
                L2Level { px: 66.1, sz: 12.0 },
                L2Level { px: 66.2, sz: 25.0 },
            ],
            ts_ms: 1000,
        };
        // Live BBO drops bid to 65.95 (so old 66.0 is pruned, 65.9 & 65.8 remain)
        // and raises ask to 66.15 (so old 66.1 is pruned, 66.2 remains)
        let patched = apply_bbo_patch(
            Some(&prev),
            L2Level { px: 65.95, sz: 5.0 },
            L2Level { px: 66.15, sz: 7.0 },
            2000,
        );
        assert_eq!(patched.bids.len(), 3);
        assert_eq!(patched.bids[0].px, 65.95);
        assert_eq!(patched.bids[0].sz, 5.0);
        assert_eq!(patched.bids[1].px, 65.9);
        assert_eq!(patched.asks.len(), 2);
        assert_eq!(patched.asks[0].px, 66.15);
        assert_eq!(patched.asks[1].px, 66.2);
    }

    #[test]
    fn test_perp_only_pair_updates_continuously_while_spot_wins_when_present() {
        let state = Arc::new(RwLock::new(HyperCoreFeedState::default()));
        let mut coin_map = HashMap::new();
        coin_map.insert("ETH".to_string(), ("ETH".to_string(), "USDC".to_string(), false));
        coin_map.insert("@107".to_string(), ("HYPE".to_string(), "USDC".to_string(), true));
        coin_map.insert("HYPE".to_string(), ("HYPE".to_string(), "USDC".to_string(), false));

        let bbo_msg = |coin: &str, bid: &str, ask: &str, t: u64| {
            format!(
                r#"{{"channel":"bbo","data":{{"coin":"{coin}","time":{t},"bbo":[{{"px":"{bid}","sz":"10"}},{{"px":"{ask}","sz":"10"}}]}}}}"#
            )
        };

        // 1. Perp-only ETH MUST update on tick 1 AND tick 2 (previously frozen at tick 1!)
        handle_hc_msg(&bbo_msg("ETH", "1600.0", "1600.2", 1000), &coin_map, &state);
        handle_hc_msg(&bbo_msg("ETH", "1580.0", "1580.2", 2000), &coin_map, &state);
        let eth_mid = state.read().bbo_by_pair[&("ETH".into(), "USDC".into())].mid();
        assert!((eth_mid - 1580.1).abs() < 1e-6, "ETH perp must update, got {}", eth_mid);

        // 2. When Spot (@107) and Perp (HYPE) both exist, Spot wins and Perp does NOT clobber it
        handle_hc_msg(&bbo_msg("@107", "70.0", "70.2", 1000), &coin_map, &state);
        handle_hc_msg(&bbo_msg("HYPE", "69.0", "69.2", 2000), &coin_map, &state);
        let hype_mid = state.read().bbo_by_pair[&("HYPE".into(), "USDC".into())].mid();
        assert!((hype_mid - 70.1).abs() < 1e-6, "Spot must take precedence over Perp, got {}", hype_mid);
    }
}
