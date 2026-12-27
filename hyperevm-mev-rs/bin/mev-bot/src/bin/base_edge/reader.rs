use crate::routes::number;
use anyhow::{ensure, Context, Result};
use mev_core::abi::{
    call_l2_block_number, decode_aggregate3, decode_hex_bytes, encode_aggregate3, parse_address,
    Call3, Call3Result,
};
use serde_json::{json, Value};
use std::time::Duration;

pub struct Reader {
    http: reqwest::Client,
    url: String,
    mc: String,
}
impl Reader {
    pub fn new(url: String, mc: String) -> Result<Self> {
        Ok(Self {
            url,
            mc,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(10))
                .build()?,
        })
    }
    async fn read(&self, method: &str, params: Value) -> Result<Value> {
        let response = self
            .http
            .post(&self.url)
            .json(&json!({"jsonrpc":"2.0","method":method,"params":params,"id":1}))
            .send()
            .await
            .map_err(|e| e.without_url())?;
        ensure!(
            response.status().is_success(),
            "{} HTTP {}",
            method,
            response.status()
        );
        let data: Value = response.json().await.map_err(|e| e.without_url())?;
        ensure!(
            data["id"] == 1 && data.get("error").is_none() && !data["result"].is_null(),
            "{} RPC failure ({})",
            method,
            data["error"]["code"]
        );
        Ok(data["result"].clone())
    }
    pub async fn verify(&self) -> Result<()> {
        ensure!(
            self.read("eth_chainId", json!([])).await? == "0x2105",
            "expected Base mainnet"
        );
        Ok(())
    }
    pub async fn head(&self) -> Result<u64> {
        let v = self.read("eth_blockNumber", json!([])).await?;
        quantity(&v)
    }
    pub async fn logs(&self, filter: Value) -> Result<Vec<Value>> {
        Ok(serde_json::from_value(
            self.read("eth_getLogs", json!([filter])).await?,
        )?)
    }
    pub async fn header(&self, block: u64) -> Result<Value> {
        // Some providers return zero for BASEFEE during eth_call even on a nonzero-fee block.
        let header = self
            .read(
                "eth_getBlockByNumber",
                json!([format!("{block:#x}"), false]),
            )
            .await?;
        ensure!(
            quantity(&header["number"])? == block,
            "unexpected header height"
        );
        mev_core::abi::parse_bytes32(header["hash"].as_str().context("missing block hash")?)?;
        Ok(header)
    }
    pub async fn batch(
        &self,
        block: u64,
        hash: &Value,
        mut calls: Vec<Call3>,
    ) -> Result<Vec<Call3Result>> {
        calls.push(call_l2_block_number(8453, parse_address(&self.mc)?, false));
        let args = json!([{"to":self.mc,"data":format!("0x{}",hex::encode(encode_aggregate3(&calls)))},{"blockHash":hash,"requireCanonical":true}]);
        let v = self.read("eth_call", args).await?;
        let mut result =
            decode_aggregate3(&decode_hex_bytes(v.as_str().context("bad eth_call")?)?)?;
        ensure!(result.len() == calls.len(), "incomplete multicall");
        ensure!(
            number(&result.pop().unwrap())? == block as u128,
            "RPC did not serve requested block"
        );
        Ok(result)
    }
}
pub fn quantity(v: &Value) -> Result<u64> {
    Ok(u64::from_str_radix(
        v.as_str()
            .and_then(|s| s.strip_prefix("0x"))
            .context("invalid hex quantity")?,
        16,
    )?)
}
