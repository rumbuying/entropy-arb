use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use mev_core::abi::{
    decode_aggregate3, decode_hex_bytes, encode_aggregate3, parse_address, Call3, Call3Result,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tracing::{debug, info, warn};

#[derive(Clone)]
pub struct EvmRpcClient {
    http: reqwest::Client,
    rpc_url: String,
    multicall3_hex: String,
    next_id: Arc<AtomicU64>,
}

#[derive(Debug, Deserialize)]
struct JsonRpcResp {
    #[serde(default, deserialize_with = "present_result")]
    result: Option<Value>,
    error: Option<JsonRpcErr>,
}

// JSON null means an unmined transaction, while an absent result is malformed.
fn present_result<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(d).map(Some)
}

#[derive(Debug, Deserialize)]
struct JsonRpcErr {
    code: i64,
    message: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct EthLog {
    pub address: String,
    pub topics: Vec<String>,
    pub data: String,
    #[serde(rename = "blockNumber")]
    pub block_number: String,
    #[serde(default, rename = "transactionHash")]
    pub transaction_hash: String,
    #[serde(default, rename = "logIndex")]
    pub log_index: String,
}

impl EvmRpcClient {
    pub fn new(rpc_url: String, multicall3_address: &str, timeout_ms: u64) -> Result<Self> {
        let _ = parse_address(multicall3_address)?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(timeout_ms))
            .pool_idle_timeout(Duration::from_secs(90))
            .tcp_keepalive(Duration::from_secs(30))
            .user_agent("hyperevm-mev-shadow/0.1")
            .build()?;
        Ok(Self {
            http,
            rpc_url,
            multicall3_hex: multicall3_address.to_lowercase(),
            next_id: Arc::new(AtomicU64::new(1)),
        })
    }

    async fn call_raw(&self, method: &str, params: Value) -> Result<(Value, f64)> {
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            let body = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            });
            let t0 = Instant::now();
            let resp = self.http.post(&self.rpc_url).json(&body).send().await;
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

            match resp {
                Ok(r) => {
                    let status = r.status();
                    if status.as_u16() == 429 && attempt < 3 {
                        tokio::time::sleep(Duration::from_millis(300 * attempt as u64)).await;
                        continue;
                    }
                    let parsed: JsonRpcResp = r
                        .json()
                        .await
                        .with_context(|| format!("invalid JSON-RPC response for {}", method))?;
                    if let Some(err) = parsed.error {
                        // -32005 is HyperEVM public RPC rate-limited
                        if (err.code == -32005 || err.message.contains("rate limit")) && attempt < 3
                        {
                            tokio::time::sleep(Duration::from_millis(400 * attempt as u64)).await;
                            continue;
                        }
                        return Err(anyhow!(
                            "RPC error {} (code {}): {}",
                            method,
                            err.code,
                            err.message
                        ));
                    }
                    let res = parsed
                        .result
                        .ok_or_else(|| anyhow!("missing result field for {}", method))?;
                    return Ok((res, elapsed_ms));
                }
                Err(e) => {
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue;
                    }
                    return Err(anyhow!("HTTP RPC error {}: {}", method, e));
                }
            }
        }
    }

    pub async fn eth_call(&self, to: &str, data: &[u8]) -> Result<(Vec<u8>, f64)> {
        self.eth_call_from(None, to, data).await
    }

    pub async fn eth_call_from(
        &self,
        from: Option<&str>,
        to: &str,
        data: &[u8],
    ) -> Result<(Vec<u8>, f64)> {
        self.eth_call_with_gas(from, to, data, None).await
    }

    pub async fn eth_call_with_gas(
        &self,
        from: Option<&str>,
        to: &str,
        data: &[u8],
        gas: Option<u64>,
    ) -> Result<(Vec<u8>, f64)> {
        let tx_obj = call_object(from, to, data, gas);
        let (val, ms) = self.call_raw("eth_call", json!([tx_obj, "latest"])).await?;
        let hex_str = val
            .as_str()
            .ok_or_else(|| anyhow!("eth_call result is not a hex string"))?;
        Ok((decode_hex_bytes(hex_str)?, ms))
    }

    pub async fn eth_get_transaction_count(&self, addr: &str, block_tag: &str) -> Result<u64> {
        let (val, _) = self
            .call_raw("eth_getTransactionCount", json!([addr, block_tag]))
            .await?;
        let hex_str = val
            .as_str()
            .ok_or_else(|| anyhow!("eth_getTransactionCount result is not hex"))?;
        let trimmed = hex_str
            .trim()
            .strip_prefix("0x")
            .or_else(|| hex_str.trim().strip_prefix("0X"))
            .unwrap_or(hex_str.trim());
        Ok(u64::from_str_radix(trimmed, 16)?)
    }

    pub async fn eth_get_balance(&self, addr: &str) -> Result<u128> {
        let (val, _) = self
            .call_raw("eth_getBalance", json!([addr, "latest"]))
            .await?;
        let hex_str = val
            .as_str()
            .ok_or_else(|| anyhow!("eth_getBalance result is not hex"))?;
        let trimmed = hex_str
            .trim()
            .strip_prefix("0x")
            .or_else(|| hex_str.trim().strip_prefix("0X"))
            .unwrap_or(hex_str.trim());
        Ok(u128::from_str_radix(trimmed, 16)?)
    }

    pub async fn eth_send_raw_transaction(&self, raw_tx: &[u8]) -> Result<String> {
        let raw_hex = format!("0x{}", hex::encode(raw_tx));
        let (val, _) = self
            .call_raw("eth_sendRawTransaction", json!([raw_hex]))
            .await?;
        let hash = val
            .as_str()
            .ok_or_else(|| anyhow!("eth_sendRawTransaction result is not tx hash"))?;
        Ok(hash.to_string())
    }

    pub async fn eth_get_transaction_receipt(&self, tx_hash: &str) -> Result<Option<Value>> {
        let (val, _) = self
            .call_raw("eth_getTransactionReceipt", json!([tx_hash]))
            .await?;
        if val.is_null() {
            Ok(None)
        } else {
            Ok(Some(val))
        }
    }

    pub async fn multicall3_aggregate3(&self, calls: &[Call3]) -> Result<(Vec<Call3Result>, f64)> {
        if calls.is_empty() {
            return Ok((Vec::new(), 0.0));
        }
        let payload = encode_aggregate3(calls);
        let (raw, ms) = self.eth_call(&self.multicall3_hex, &payload).await?;
        let decoded = decode_aggregate3(&raw)?;
        if decoded.len() != calls.len() {
            return Err(anyhow!(
                "multicall3 length mismatch: sent {}, got {}",
                calls.len(),
                decoded.len()
            ));
        }
        Ok((decoded, ms))
    }

    pub async fn eth_get_logs(
        &self,
        addresses: &[String],
        from_block: u64,
        to_block: u64,
        topic0_list: &[&str],
    ) -> Result<(Vec<EthLog>, f64)> {
        self.eth_get_logs_with_topic1(addresses, from_block, to_block, topic0_list, None)
            .await
    }

    pub async fn eth_get_logs_with_topic1(
        &self,
        addresses: &[String],
        from_block: u64,
        to_block: u64,
        topic0_list: &[&str],
        topic1_list: Option<&[String]>,
    ) -> Result<(Vec<EthLog>, f64)> {
        let topics_val = match topic1_list {
            Some(t1) if !t1.is_empty() => json!([topic0_list, t1]),
            _ => json!([topic0_list]),
        };
        let filter = json!({
            "address": addresses,
            "fromBlock": format!("0x{:x}", from_block),
            "toBlock": format!("0x{:x}", to_block),
            "topics": topics_val,
        });
        let (val, ms) = self.call_raw("eth_getLogs", json!([filter])).await?;
        let logs: Vec<EthLog> = serde_json::from_value(val)?;
        Ok((logs, ms))
    }
}

/// Optional push-based HyperEVM WebSocket `newHeads` subscriber (for Alchemy WSS or self-hosted node).
pub fn spawn_evm_ws_new_heads(
    ws_url: String,
    tx: mpsc::Sender<u64>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            info!("connecting HyperEVM WSS newHeads stream...");
            match tokio_tungstenite::connect_async(&ws_url).await {
                Ok((ws_stream, _)) => {
                    info!("HyperEVM WSS connected, subscribing to newHeads");
                    let (mut write, mut read) = ws_stream.split();
                    let sub = json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "eth_subscribe",
                        "params": ["newHeads"]
                    });
                    if let Err(e) = write.send(Message::Text(sub.to_string())).await {
                        warn!("HyperEVM WSS subscribe error: {}", e);
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        continue;
                    }
                    while let Some(msg) = read.next().await {
                        match msg {
                            Ok(Message::Text(txt)) => {
                                if let Ok(v) = serde_json::from_str::<Value>(&txt) {
                                    if let Some(num_hex) = v
                                        .pointer("/params/result/number")
                                        .and_then(|x| x.as_str())
                                    {
                                        if let Ok(blk) =
                                            u64::from_str_radix(num_hex.trim_start_matches("0x"), 16)
                                        {
                                            debug!(block = blk, "WSS newHead");
                                            let _ = tx.try_send(blk);
                                        }
                                    }
                                }
                            }
                            Ok(Message::Ping(p)) => {
                                let _ = write.send(Message::Pong(p)).await;
                            }
                            Ok(Message::Close(_)) => break,
                            Err(e) => {
                                warn!("HyperEVM WSS read error: {}", e);
                                break;
                            }
                            _ => {}
                        }
                    }
                }
                Err(e) => {
                    warn!("HyperEVM WSS connect failed: {}", e);
                }
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    })
}

fn call_object(from: Option<&str>, to: &str, data: &[u8], gas: Option<u64>) -> Value {
    let mut tx = json!({ "to": to, "data": format!("0x{}", hex::encode(data)) });
    if let Some(sender) = from {
        tx["from"] = json!(sender);
    }
    if let Some(limit) = gas {
        tx["gas"] = json!(format!("0x{limit:x}"));
    }
    tx
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preflight_includes_transaction_gas_limit() {
        let tx = call_object(Some("sender"), "target", &[1, 2], Some(700000));
        assert_eq!(tx, json!({"from":"sender","to":"target","data":"0x0102","gas":"0xaae60"}));
        assert!(call_object(None, "target", &[], None).get("gas").is_none());
    }

    #[test]
    fn pending_receipt_is_distinct_from_missing_result() {
        let pending: JsonRpcResp = serde_json::from_value(json!({"result":null})).unwrap();
        assert_eq!(pending.result, Some(Value::Null));
        let missing: JsonRpcResp = serde_json::from_value(json!({})).unwrap();
        assert!(missing.result.is_none());
    }
}
