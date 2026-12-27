use anyhow::{anyhow, Context, Result};
use clap::Parser;
use futures_util::stream::{self, StreamExt};
use mev_core::abi::{
    aave_user_using_as_collateral, decode_aave_reserve_data, decode_aave_user_account_data,
    decode_address_array, decode_aggregate3, decode_erc20_symbol, decode_hex_bytes,
    decode_morpho_market_params, decode_morpho_position, decode_slot0,
    encode_aave_get_reserve_data, encode_aave_get_user_configuration, encode_aggregate3,
    encode_balance_of, encode_get_user_account_data, encode_liquidate_aave,
    encode_liquidate_morpho, encode_morpho_id_to_market_params, encode_morpho_position,
    format_address, parse_address, parse_bytes32, read_u128_word, read_u64_word, Call3,
    DecodedMorphoMarketParams, SEL_AAVE_GET_RESERVES_LIST, SEL_ERC20_SYMBOL, SEL_GET_BASEFEE,
    SEL_GET_BLOCK_NUMBER, SEL_GLOBAL_STATE, SEL_LIQUIDITY, SEL_SLOT0,
    TOPIC_AAVE_V3_LIQUIDATION_CALL, TOPIC_MORPHO_LIQUIDATE,
};
use mev_core::arb::build_usd_prices;
use mev_core::config::{ResolvedPool, ShadowConfig};
use mev_core::lending::evaluate_aave_borrower;
use mev_core::math::PoolState;
use mev_core::morpho::{market_calls, AccruedMarket};
use mev_scanner::executor::{
    compute_dynamic_gas_bid, plan_aave_tiered_routes, plan_morpho_tiered_routes_with_hf,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

#[derive(Debug, Parser)]
#[command(name = "base-p0-replay", about = "Exact online-engine P0/P1 historical replay for Base liquidations")]
struct Cli {
    #[arg(long, default_value = "config/base.toml")]
    config: PathBuf,
    #[arg(long, default_value = "reports/2026-12-26-base-liquidation/samples.csv")]
    csv: PathBuf,
    #[arg(long, default_value = "https://base-rpc.publicnode.com")]
    rpc: String,
    /// Mode: step1, step2, or p1
    #[arg(long, default_value = "step1")]
    mode: String,
    /// Optional output JSON file path
    #[arg(long)]
    out: Option<PathBuf>,
    /// Optional cache directory for receipts/txs/blocks
    #[arg(long)]
    cache_dir: Option<PathBuf>,
    #[arg(long, default_value_t = 6)]
    concurrency: usize,
    /// Include all pairs instead of only cbBTC/USDC (for diagnostics)
    #[arg(long)]
    all_pairs: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CsvSample {
    row_num: usize,
    beijing_time: String,
    block: u64,
    log_index: u64,
    protocol: String,
    pair: String,
    group: String,
    onchain_repaid_usdc: f64,
    b50_hf: Option<f64>,
    b50_result: String,
    b50_net: Option<f64>,
    b5_hf: Option<f64>,
    b5_result: String,
    b5_net: Option<f64>,
    b1_hf: Option<f64>,
    b1_result: String,
    b1_net: Option<f64>,
    b1_repay: Option<f64>,
    b1_bal_delta: Option<f64>,
    b1_exec_fee: Option<f64>,
    b1_l1_fee: Option<f64>,
    b1_sim_gwei: Option<f64>,
    b1_orig_gwei: Option<f64>,
    b1_route: String,
    pretx_replay: String,
    tx_hash: String,
}

#[derive(Debug, Clone)]
struct AaveReserveInfo {
    reserve_id: u16,
    asset: [u8; 20],
    symbol: String,
    decimals: u8,
    is_stable: bool,
    a_token: [u8; 20],
    variable_debt_token: [u8; 20],
    liq_bonus_bps: f64,
}

#[derive(Clone)]
struct ArchiveRpc {
    http: reqwest::Client,
    url: String,
    cache_dir: Option<PathBuf>,
    mem_receipts: Arc<Mutex<HashMap<String, Value>>>,
    mem_txs: Arc<Mutex<HashMap<String, Value>>>,
    mem_blocks: Arc<Mutex<HashMap<u64, Value>>>,
}

impl ArchiveRpc {
    fn new(url: String, cache_dir: Option<PathBuf>) -> Result<Self> {
        if let Some(ref d) = cache_dir {
            std::fs::create_dir_all(d)?;
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .pool_idle_timeout(Duration::from_secs(60))
            .user_agent("entropy-p0-replay/1.0")
            .build()?;
        Ok(Self {
            http,
            url,
            cache_dir,
            mem_receipts: Arc::new(Mutex::new(HashMap::new())),
            mem_txs: Arc::new(Mutex::new(HashMap::new())),
            mem_blocks: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    async fn call_raw(&self, method: &str, params: Value) -> Result<Value> {
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let body = json!({
                "jsonrpc": "2.0",
                "id": attempt,
                "method": method,
                "params": params,
            });
            let resp = self.http.post(&self.url).json(&body).send().await;
            match resp {
                Ok(r) => {
                    let status = r.status();
                    if (status.as_u16() == 429 || status.is_server_error()) && attempt < 6 {
                        tokio::time::sleep(Duration::from_millis(400 * attempt as u64)).await;
                        continue;
                    }
                    let txt = r.text().await?;
                    let v: Value = match serde_json::from_str(&txt) {
                        Ok(val) => val,
                        Err(e) => {
                            if attempt < 4 {
                                tokio::time::sleep(Duration::from_millis(300 * attempt as u64)).await;
                                continue;
                            }
                            return Err(anyhow!("invalid JSON for {method}: {e} ({})", &txt[..txt.len().min(200)]));
                        }
                    };
                    if let Some(err) = v.get("error") {
                        let msg = err.get("message").and_then(|x| x.as_str()).unwrap_or("rpc error");
                        let code = err.get("code").and_then(|x| x.as_i64()).unwrap_or(0);
                        let retryable = code == -32005
                            || code == -32016
                            || msg.to_lowercase().contains("rate")
                            || msg.to_lowercase().contains("limit")
                            || msg.to_lowercase().contains("timeout")
                            || msg.to_lowercase().contains("header not found");
                        if retryable && attempt < 5 {
                            tokio::time::sleep(Duration::from_millis(500 * attempt as u64)).await;
                            continue;
                        }
                        return Err(anyhow!("RPC {method} error ({code}): {msg}"));
                    }
                    return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                }
                Err(e) => {
                    if attempt < 5 {
                        tokio::time::sleep(Duration::from_millis(400 * attempt as u64)).await;
                        continue;
                    }
                    return Err(anyhow!("HTTP {method} error: {e}"));
                }
            }
        }
    }

    async fn eth_get_code(&self, addr: &str) -> Result<String> {
        let v = self.call_raw("eth_getCode", json!([addr, "latest"])).await?;
        v.as_str()
            .map(ToString::to_string)
            .ok_or_else(|| anyhow!("eth_getCode returned non-string"))
    }

    async fn eth_get_receipt(&self, tx_hash: &str) -> Result<Value> {
        let key = tx_hash.to_lowercase();
        if let Some(v) = self.mem_receipts.lock().await.get(&key) {
            return Ok(v.clone());
        }
        if let Some(ref dir) = self.cache_dir {
            let p = dir.join(format!("rcpt_{key}.json"));
            if p.exists() {
                if let Ok(txt) = std::fs::read_to_string(&p) {
                    if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                        self.mem_receipts.lock().await.insert(key, val.clone());
                        return Ok(val);
                    }
                }
            }
        }
        let val = self.call_raw("eth_getTransactionReceipt", json!([key])).await?;
        if val.is_null() {
            return Err(anyhow!("null receipt for {key}"));
        }
        if let Some(ref dir) = self.cache_dir {
            let p = dir.join(format!("rcpt_{key}.json"));
            let _ = std::fs::write(&p, serde_json::to_string(&val).unwrap_or_default());
        }
        self.mem_receipts.lock().await.insert(key, val.clone());
        Ok(val)
    }

    async fn eth_get_tx(&self, tx_hash: &str) -> Result<Value> {
        let key = tx_hash.to_lowercase();
        if let Some(v) = self.mem_txs.lock().await.get(&key) {
            return Ok(v.clone());
        }
        if let Some(ref dir) = self.cache_dir {
            let p = dir.join(format!("tx_{key}.json"));
            if p.exists() {
                if let Ok(txt) = std::fs::read_to_string(&p) {
                    if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                        self.mem_txs.lock().await.insert(key, val.clone());
                        return Ok(val);
                    }
                }
            }
        }
        let val = self.call_raw("eth_getTransactionByHash", json!([key])).await?;
        if let Some(ref dir) = self.cache_dir {
            let p = dir.join(format!("tx_{key}.json"));
            let _ = std::fs::write(&p, serde_json::to_string(&val).unwrap_or_default());
        }
        self.mem_txs.lock().await.insert(key, val.clone());
        Ok(val)
    }

    async fn eth_get_block(&self, block: u64) -> Result<Value> {
        if let Some(v) = self.mem_blocks.lock().await.get(&block) {
            return Ok(v.clone());
        }
        if let Some(ref dir) = self.cache_dir {
            let p = dir.join(format!("blk_{block}.json"));
            if p.exists() {
                if let Ok(txt) = std::fs::read_to_string(&p) {
                    if let Ok(val) = serde_json::from_str::<Value>(&txt) {
                        self.mem_blocks.lock().await.insert(block, val.clone());
                        return Ok(val);
                    }
                }
            }
        }
        let val = self.call_raw("eth_getBlockByNumber", json!([format!("0x{block:x}"), false])).await?;
        if let Some(ref dir) = self.cache_dir {
            let p = dir.join(format!("blk_{block}.json"));
            let _ = std::fs::write(&p, serde_json::to_string(&val).unwrap_or_default());
        }
        self.mem_blocks.lock().await.insert(block, val.clone());
        Ok(val)
    }

    async fn eth_call_at(
        &self,
        from: Option<&str>,
        to: &str,
        data: &[u8],
        gas: Option<u64>,
        block: u64,
        state_override: Option<&Value>,
    ) -> Result<Vec<u8>> {
        let mut tx = json!({
            "to": to,
            "data": format!("0x{}", hex::encode(data)),
        });
        if let Some(f) = from {
            tx["from"] = json!(f);
        }
        if let Some(g) = gas {
            tx["gas"] = json!(format!("0x{g:x}"));
        }
        let blk_hex = format!("0x{block:x}");
        let params = match state_override {
            Some(ov) => json!([tx, blk_hex, ov]),
            None => json!([tx, blk_hex]),
        };
        let v = self.call_raw("eth_call", params).await?;
        let s = v.as_str().ok_or_else(|| anyhow!("eth_call non-string result"))?;
        decode_hex_bytes(s)
    }

    async fn multicall3_at(
        &self,
        mc3_hex: &str,
        calls: &[Call3],
        block: u64,
    ) -> Result<Vec<mev_core::abi::Call3Result>> {
        let cd = encode_aggregate3(calls);
        let raw = self.eth_call_at(None, mc3_hex, &cd, None, block, None).await?;
        let decoded = decode_aggregate3(&raw)?;
        if decoded.len() != calls.len() {
            return Err(anyhow!("multicall3 mismatch: sent {}, got {}", calls.len(), decoded.len()));
        }
        Ok(decoded)
    }
}

fn parse_csv_f64(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        t.parse::<f64>().ok()
    }
}

fn load_samples_csv(path: &Path) -> Result<Vec<CsvSample>> {
    let txt = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read {}", path.display()))?;
    let mut out = Vec::new();
    for (idx, line) in txt.lines().enumerate() {
        if idx == 0 || line.trim().is_empty() {
            continue;
        }
        let cols: Vec<&str> = line.split(',').collect();
        if cols.len() < 25 {
            continue;
        }
        let link = cols[24].trim();
        let tx_hash = link
            .rsplit('/')
            .next()
            .unwrap_or("")
            .trim()
            .to_lowercase();
        out.push(CsvSample {
            row_num: idx + 1,
            beijing_time: cols[0].trim().to_string(),
            block: cols[1].trim().parse().unwrap_or(0),
            log_index: cols[2].trim().parse().unwrap_or(0),
            protocol: cols[3].trim().to_string(),
            pair: cols[4].trim().to_string(),
            group: cols[5].trim().to_string(),
            onchain_repaid_usdc: cols[6].trim().parse().unwrap_or(0.0),
            b50_hf: parse_csv_f64(cols[7]),
            b50_result: cols[8].trim().to_string(),
            b50_net: parse_csv_f64(cols[9]),
            b5_hf: parse_csv_f64(cols[10]),
            b5_result: cols[11].trim().to_string(),
            b5_net: parse_csv_f64(cols[12]),
            b1_hf: parse_csv_f64(cols[13]),
            b1_result: cols[14].trim().to_string(),
            b1_net: parse_csv_f64(cols[15]),
            b1_repay: parse_csv_f64(cols[16]),
            b1_bal_delta: parse_csv_f64(cols[17]),
            b1_exec_fee: parse_csv_f64(cols[18]),
            b1_l1_fee: parse_csv_f64(cols[19]),
            b1_sim_gwei: parse_csv_f64(cols[20]),
            b1_orig_gwei: parse_csv_f64(cols[21]),
            b1_route: cols[22].trim().to_string(),
            pretx_replay: cols[23].trim().to_string(),
            tx_hash,
        });
    }
    Ok(out)
}

fn parse_hex_u64(v: Option<&Value>) -> u64 {
    v.and_then(|x| x.as_str())
        .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
        .unwrap_or(0)
}

fn parse_hex_u128(v: Option<&Value>) -> u128 {
    v.and_then(|x| x.as_str())
        .and_then(|s| u128::from_str_radix(s.trim_start_matches("0x"), 16).ok())
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
struct ExtractedEvent {
    borrower: [u8; 20],
    borrower_hex: String,
    market_id: Option<[u8; 32]>,
    _orig_coll_asset: Option<[u8; 20]>,
    _orig_debt_asset: Option<[u8; 20]>,
    tx_index: u64,
    l1_fee_wei: u128,
    eff_gas_price_wei: u128,
    gas_used: u64,
    liq_logs_in_tx: usize,
}

fn extract_event_from_receipt(receipt: &Value, sample: &CsvSample) -> Result<ExtractedEvent> {
    let logs = receipt
        .get("logs")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("receipt missing logs"))?;
    let tx_index = parse_hex_u64(receipt.get("transactionIndex"));
    let l1_fee_wei = parse_hex_u128(receipt.get("l1Fee"));
    let eff_gas_price_wei = parse_hex_u128(receipt.get("effectiveGasPrice"));
    let gas_used = parse_hex_u64(receipt.get("gasUsed"));

    let mut liq_logs_in_tx = 0usize;
    let mut matched: Option<&Value> = None;
    for lg in logs {
        let t0 = lg
            .get("topics")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if t0.eq_ignore_ascii_case(TOPIC_MORPHO_LIQUIDATE)
            || t0.eq_ignore_ascii_case(TOPIC_AAVE_V3_LIQUIDATION_CALL)
        {
            liq_logs_in_tx += 1;
        }
        let li = parse_hex_u64(lg.get("logIndex"));
        if li == sample.log_index {
            matched = Some(lg);
        }
    }
    let lg = matched.ok_or_else(|| {
        anyhow!("logIndex {} not found in tx {}", sample.log_index, sample.tx_hash)
    })?;
    let topics = lg
        .get("topics")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("log missing topics"))?;
    if topics.len() < 4 {
        return Err(anyhow!("expected 4 topics on liquidation log"));
    }
    let raw_bor = topics[3].as_str().unwrap_or("").trim_start_matches("0x");
    let borrower_hex = format!("0x{}", &raw_bor[raw_bor.len().saturating_sub(40)..]).to_lowercase();
    let borrower = parse_address(&borrower_hex)?;

    if sample.protocol == "Morpho" {
        let mid_hex = topics[1].as_str().unwrap_or("");
        let market_id = parse_bytes32(mid_hex)?;
        Ok(ExtractedEvent {
            borrower,
            borrower_hex,
            market_id: Some(market_id),
            _orig_coll_asset: None,
            _orig_debt_asset: None,
            tx_index,
            l1_fee_wei,
            eff_gas_price_wei,
            gas_used,
            liq_logs_in_tx,
        })
    } else {
        let raw_c = topics[1].as_str().unwrap_or("").trim_start_matches("0x");
        let raw_d = topics[2].as_str().unwrap_or("").trim_start_matches("0x");
        let c_hex = format!("0x{}", &raw_c[raw_c.len().saturating_sub(40)..]).to_lowercase();
        let d_hex = format!("0x{}", &raw_d[raw_d.len().saturating_sub(40)..]).to_lowercase();
        Ok(ExtractedEvent {
            borrower,
            borrower_hex,
            market_id: None,
            _orig_coll_asset: Some(parse_address(&c_hex)?),
            _orig_debt_asset: Some(parse_address(&d_hex)?),
            tx_index,
            l1_fee_wei,
            eff_gas_price_wei,
            gas_used,
            liq_logs_in_tx,
        })
    }
}

async fn load_aave_reserves(
    rpc: &ArchiveRpc,
    cfg: &ShadowConfig,
    mc3_hex: &str,
    aave_pool: [u8; 20],
    block: u64,
) -> Result<Vec<AaveReserveInfo>> {
    let pool_hex = format_address(&aave_pool);
    let raw = rpc
        .eth_call_at(None, &pool_hex, &SEL_AAVE_GET_RESERVES_LIST, None, block, None)
        .await?;
    let assets = decode_address_array(&raw)?;
    let mut calls = Vec::with_capacity(assets.len() * 2);
    for a in &assets {
        calls.push(Call3 {
            target: aave_pool,
            allow_failure: true,
            call_data: encode_aave_get_reserve_data(a),
        });
        calls.push(Call3 {
            target: *a,
            allow_failure: true,
            call_data: SEL_ERC20_SYMBOL.to_vec(),
        });
    }
    let results = rpc.multicall3_at(mc3_hex, &calls, block).await?;
    let mut tok_map = HashMap::new();
    for t in &cfg.tokens {
        if let Ok(a) = parse_address(&t.address) {
            tok_map.insert(a, (t.symbol.clone(), t.decimals, t.is_stable));
        }
    }
    let mut out = Vec::new();
    for (i, a) in assets.iter().enumerate() {
        let rd_r = &results[i * 2];
        let sym_r = &results[i * 2 + 1];
        if !rd_r.success {
            continue;
        }
        let Ok(rd) = decode_aave_reserve_data(&rd_r.return_data) else {
            continue;
        };
        let (sym, dec, is_stable) = if let Some(m) = tok_map.get(a) {
            m.clone()
        } else {
            let s = if sym_r.success {
                decode_erc20_symbol(&sym_r.return_data).unwrap_or_else(|_| format_address(a))
            } else {
                format_address(a)
            };
            let st = s.to_uppercase().contains("USD");
            let d = if rd.decimals > 0 { rd.decimals } else { 18 };
            (s, d, st)
        };
        out.push(AaveReserveInfo {
            reserve_id: rd.reserve_id,
            asset: *a,
            symbol: sym,
            decimals: dec,
            is_stable,
            a_token: rd.a_token,
            variable_debt_token: rd.variable_debt_token,
            liq_bonus_bps: rd.liq_bonus_bps,
        });
    }
    Ok(out)
}

fn resolve_token_px(symbol: &str, is_stable: bool, usd_prices: &HashMap<String, f64>) -> f64 {
    if is_stable {
        return 1.0;
    }
    if let Some(&px) = usd_prices.get(symbol) {
        if px > 0.0 && px.is_finite() {
            return px;
        }
    }
    let u = symbol.to_uppercase();
    if u.contains("USD") || u.contains("DAI") {
        return 1.0;
    }
    if u.contains("EUR") {
        return usd_prices.get("EURC").copied().unwrap_or(1.05);
    }
    if u.contains("BTC") {
        return usd_prices.get("cbBTC").or_else(|| usd_prices.get("BTC")).copied().unwrap_or(0.0);
    }
    if u.contains("ETH") {
        return usd_prices.get("WETH").or_else(|| usd_prices.get("ETH")).copied().unwrap_or(0.0);
    }
    if u.contains("SOL") {
        return usd_prices.get("SOL").copied().unwrap_or(0.0);
    }
    if u.contains("XRP") {
        return usd_prices.get("cbXRP").copied().unwrap_or(0.0);
    }
    if u.contains("DOGE") {
        return usd_prices.get("cbDOGE").copied().unwrap_or(0.0);
    }
    if u.contains("ZEC") {
        return usd_prices.get("cbZEC").copied().unwrap_or(0.0);
    }
    if u.contains("AAVE") {
        return usd_prices.get("AAVE").copied().unwrap_or(0.0);
    }
    0.0
}

#[derive(Debug, Clone, Serialize)]
struct Step1Outcome {
    row_num: usize,
    block: u64,
    log_index: u64,
    protocol: String,
    pair: String,
    tx_hash: String,
    borrower: String,
    csv_status: String,
    csv_net_usd: Option<f64>,
    csv_repay_usd: Option<f64>,
    csv_route: String,
    online_hf: Option<f64>,
    online_debt_usd: Option<f64>,
    online_status: String,
    online_route: String,
    online_tier: String,
    online_repay_usd: Option<f64>,
    online_bal_delta_usd: Option<f64>,
    online_exec_fee_usd: Option<f64>,
    online_l1_fee_usd: Option<f64>,
    online_net_usd: Option<f64>,
    online_sim_gwei: Option<f64>,
    planned_tiers: Vec<String>,
    rejected_tiers: Vec<String>,
    sim_errors: Vec<String>,
    cbbtc_pool_liq_summary: String,
    aave_chosen_pair: Option<String>,
    aave_all_colls: Vec<String>,
    aave_all_debts: Vec<String>,
    change_reason: String,
}

async fn evaluate_single_at_block(
    rpc: &ArchiveRpc,
    cfg: &ShadowConfig,
    pools: &[ResolvedPool],
    mc3_addr: [u8; 20],
    mc3_hex: &str,
    morpho_addr: [u8; 20],
    aave_addr: [u8; 20],
    liq_hex: &str,
    owner_hex: &str,
    state_override: &Value,
    morpho_params_cache: &Arc<Mutex<HashMap<[u8; 32], DecodedMorphoMarketParams>>>,
    aave_reserves: &[AaveReserveInfo],
    sample: &CsvSample,
    ev: &ExtractedEvent,
    eval_block: u64,
) -> Step1Outcome {
    let mut out = Step1Outcome {
        row_num: sample.row_num,
        block: sample.block,
        log_index: sample.log_index,
        protocol: sample.protocol.clone(),
        pair: sample.pair.clone(),
        tx_hash: sample.tx_hash.clone(),
        borrower: ev.borrower_hex.clone(),
        csv_status: sample.b1_result.clone(),
        csv_net_usd: sample.b1_net,
        csv_repay_usd: sample.b1_repay,
        csv_route: sample.b1_route.clone(),
        online_hf: None,
        online_debt_usd: None,
        online_status: "missing_state".into(),
        online_route: String::new(),
        online_tier: String::new(),
        online_repay_usd: None,
        online_bal_delta_usd: None,
        online_exec_fee_usd: None,
        online_l1_fee_usd: None,
        online_net_usd: None,
        online_sim_gwei: None,
        planned_tiers: Vec::new(),
        rejected_tiers: Vec::new(),
        sim_errors: Vec::new(),
        cbbtc_pool_liq_summary: String::new(),
        aave_chosen_pair: None,
        aave_all_colls: Vec::new(),
        aave_all_debts: Vec::new(),
        change_reason: String::new(),
    };

    // Fetch Morpho market params if needed (cached)
    let morpho_mp = if sample.protocol == "Morpho" {
        let mid = ev.market_id.unwrap();
        let existing = morpho_params_cache.lock().await.get(&mid).cloned();
        match existing {
            Some(mp) => Some(mp),
            None => {
                let cd = encode_morpho_id_to_market_params(&mid);
                match rpc.eth_call_at(None, &format_address(&morpho_addr), &cd, None, eval_block, None).await {
                    Ok(raw) => match decode_morpho_market_params(&raw) {
                        Ok(mp) => {
                            morpho_params_cache.lock().await.insert(mid, mp);
                            Some(mp)
                        }
                        Err(e) => {
                            out.change_reason = format!("decode_mp_err:{e}");
                            return out;
                        }
                    },
                    Err(e) => {
                        out.change_reason = format!("rpc_mp_err:{e}");
                        return out;
                    }
                }
            }
        }
    } else {
        None
    };

    // Build single Multicall3 at eval_block: [blockNum, basefee] + [pools slot0/liq] + [protocol state]
    let mut calls = Vec::with_capacity(2 + pools.len() * 2 + 80);
    calls.push(Call3 { target: mc3_addr, allow_failure: true, call_data: SEL_GET_BLOCK_NUMBER.to_vec() });
    calls.push(Call3 { target: mc3_addr, allow_failure: true, call_data: SEL_GET_BASEFEE.to_vec() });
    let pool_start = calls.len();
    for p in pools {
        let sel = if p.kind == "algebra" { SEL_GLOBAL_STATE } else { SEL_SLOT0 };
        calls.push(Call3 { target: p.address, allow_failure: true, call_data: sel.to_vec() });
        calls.push(Call3 { target: p.address, allow_failure: true, call_data: SEL_LIQUIDITY.to_vec() });
    }
    let proto_start = calls.len();
    if let Some(mp) = morpho_mp {
        let mid = ev.market_id.unwrap();
        calls.extend(market_calls(morpho_addr, &mid, &mp));
        calls.push(Call3 {
            target: morpho_addr,
            allow_failure: true,
            call_data: encode_morpho_position(&mid, &ev.borrower),
        });
    } else {
        calls.push(Call3 {
            target: aave_addr,
            allow_failure: true,
            call_data: encode_get_user_account_data(&ev.borrower),
        });
        calls.push(Call3 {
            target: aave_addr,
            allow_failure: true,
            call_data: encode_aave_get_user_configuration(&ev.borrower),
        });
        for r in aave_reserves {
            calls.push(Call3 { target: r.a_token, allow_failure: true, call_data: encode_balance_of(&ev.borrower) });
            calls.push(Call3 { target: r.variable_debt_token, allow_failure: true, call_data: encode_balance_of(&ev.borrower) });
            calls.push(Call3 { target: r.asset, allow_failure: true, call_data: encode_balance_of(&morpho_addr) });
        }
    }

    let results = match rpc.multicall3_at(mc3_hex, &calls, eval_block).await {
        Ok(r) => r,
        Err(e) => {
            out.change_reason = format!("multicall3_err:{e}");
            return out;
        }
    };

    let basefee_wei = if results[1].success && results[1].return_data.len() >= 32 {
        read_u64_word(&results[1].return_data, 0).unwrap_or(0)
    } else {
        0
    };

    let mut pool_states: HashMap<usize, PoolState> = HashMap::new();
    let mut cbbtc_diag: Vec<String> = Vec::new();
    for (i, p) in pools.iter().enumerate() {
        let r_s = &results[pool_start + i * 2];
        let r_l = &results[pool_start + i * 2 + 1];
        if !r_s.success || !r_l.success || r_l.return_data.len() < 32 {
            if p.name.contains("cbBTC") {
                cbbtc_diag.push(format!("{}:ERR", p.name));
            }
            continue;
        }
        let Ok(s0) = decode_slot0(&r_s.return_data, p.kind == "algebra") else { continue };
        let Ok(liq) = read_u128_word(&r_l.return_data, 0) else { continue };
        if let Some(st) = PoolState::from_raw(p, eval_block, s0.sqrt_price_x96, s0.tick, liq, s0.dynamic_fee_bps) {
            if p.name.contains("cbBTC") {
                let v_usdc = if p.token0.symbol == "USDC" { st.virtual_res0 } else if p.token1.symbol == "USDC" { st.virtual_res1 } else { 0.0 };
                let v_btc = if p.token0.symbol == "cbBTC" { st.virtual_res0 } else { st.virtual_res1 };
                cbbtc_diag.push(format!("{}:vBTC={:.2}/vUSD=${:.0}", p.name, v_btc, v_usdc));
            }
            pool_states.insert(p.id, st);
        } else if p.name.contains("cbBTC") {
            cbbtc_diag.push(format!("{}:L=0", p.name));
        }
    }
    out.cbbtc_pool_liq_summary = cbbtc_diag.join(" | ");

    let usd_prices = build_usd_prices(&cfg.tokens, pools, &pool_states, &HashMap::new());
    let weth_usd = usd_prices.get("WETH").copied().filter(|p| *p > 0.0).unwrap_or(3400.0);
    let l1_fee_usd = ((ev.l1_fee_wei as f64) / 1e18) * weth_usd;
    out.online_l1_fee_usd = Some((l1_fee_usd * 1e6).round() / 1e6);

    let min_profit_raw: u128 = (cfg.execution.min_net_profit_usd * 1e6).ceil() as u128;

    if let Some(mp) = morpho_mp {
        let mkt = match AccruedMarket::decode(&results[proto_start..proto_start + 3]) {
            Ok(m) => m,
            Err(e) => {
                out.change_reason = format!("morpho_mkt_err:{e}");
                return out;
            }
        };
        let pos_res = &results[proto_start + 3];
        if !pos_res.success || pos_res.return_data.len() < 96 {
            out.change_reason = "morpho_pos_fail".into();
            return out;
        }
        let Ok(pos) = decode_morpho_position(&pos_res.return_data) else {
            out.change_reason = "morpho_pos_decode_fail".into();
            return out;
        };
        if pos.borrow_shares_raw == 0 || pos.collateral_raw == 0 {
            out.online_status = "未达清算线".into();
            out.change_reason = "zero_position".into();
            return out;
        }
        let Ok((borrowed_assets, _coll_in_loan, hf)) = mkt.health(&pos, mp.lltv_raw) else {
            out.change_reason = "morpho_health_err".into();
            return out;
        };
        let debt_usd = borrowed_assets / 1e6; // USDC loan token
        let coll_human = (pos.collateral_raw as f64) / 1e8; // cbBTC 8 dec
        out.online_hf = Some(hf);
        out.online_debt_usd = Some(debt_usd);
        if hf >= 1.0 {
            out.online_status = "未达清算线".into();
            return out;
        }

        let plan = plan_morpho_tiered_routes_with_hf(
            mp.collateral_token,
            mp.loan_token,
            pos.borrow_shares_raw,
            pos.collateral_raw,
            coll_human,
            debt_usd,
            hf,
            pools,
            &pool_states,
        );
        out.rejected_tiers = plan.rejected_reasons.clone();
        out.planned_tiers = plan
            .routable
            .iter()
            .map(|t| format!("{}[{}~${:.0}]", t.route.route_desc, t.label, t.target_usd))
            .collect();
        if plan.routable.is_empty() {
            out.online_status = "无可用路由".into();
            out.change_reason = format!("no_routable_tier:{}", plan.rejected_reasons.join(";"));
            return out;
        }

        // Simulate ALL planned candidates in parallel, exact same winner selection as executor.rs!
        let mut best: Option<(u128, String, String, f64)> = None;
        let mut saw_insufficient_profit = false;
        let mut saw_other_revert = false;
        for t in &plan.routable {
            let cd = encode_liquidate_morpho(
                &mp,
                &ev.borrower,
                t.seized_assets,
                t.repaid_shares,
                &t.route.steps,
                min_profit_raw,
            );
            let est_repay_usd = if t.repaid_shares > 0 {
                debt_usd * ((t.repaid_shares as f64) / (pos.borrow_shares_raw as f64))
            } else {
                debt_usd
            };
            match rpc
                .eth_call_at(
                    Some(owner_hex),
                    liq_hex,
                    &cd,
                    Some(cfg.execution.gas_limit_morpho),
                    eval_block,
                    Some(state_override),
                )
                .await
            {
                Ok(ret) if ret.len() >= 32 => {
                    let profit_raw = read_u128_word(&ret, 0).unwrap_or(0);
                    if profit_raw > 0 && best.as_ref().map(|b| profit_raw > b.0).unwrap_or(true) {
                        best = Some((profit_raw, t.route.route_desc.clone(), t.label.clone(), est_repay_usd));
                    }
                }
                Ok(_) => {
                    saw_other_revert = true;
                    out.sim_errors.push(format!("{}:empty_ret", t.label));
                }
                Err(e) => {
                    let s = format!("{e:#}");
                    if s.contains("0x1a93b025") || s.to_lowercase().contains("insufficientprofit") {
                        saw_insufficient_profit = true;
                    } else {
                        saw_other_revert = true;
                    }
                    out.sim_errors.push(format!("{}({}):{}", t.label, t.route.route_desc, &s[..s.len().min(120)]));
                }
            }
        }

        let Some((profit_raw, best_route, best_tier, repay_usd)) = best else {
            out.online_status = if saw_insufficient_profit && !saw_other_revert {
                "利润不足".into()
            } else if saw_insufficient_profit {
                "利润不足".into()
            } else {
                "试算未通过".into()
            };
            out.change_reason = if sample.b1_result == "通过" {
                format!("REGRESSION_LOST_PASS: planned={:?} errs={:?}", out.planned_tiers, out.sim_errors)
            } else {
                String::new()
            };
            return out;
        };

        let bal_delta = (profit_raw as f64) / 1e6;
        out.online_route = best_route;
        out.online_tier = best_tier;
        out.online_repay_usd = Some((repay_usd * 1e6).round() / 1e6);
        out.online_bal_delta_usd = Some((bal_delta * 1e6).round() / 1e6);

        let Some(bid) = compute_dynamic_gas_bid(
            bal_delta,
            basefee_wei,
            cfg.execution.gas_limit_morpho,
            weth_usd,
            &cfg.execution,
        ) else {
            out.online_status = "费用或净利未达标".into();
            out.change_reason = format!("gas_bid_rejected(gross=${bal_delta:.2})");
            return out;
        };
        let eff_gwei = ((basefee_wei as u128 + bid.priority_fee_wei) as f64) / 1e9;
        let net_usd = bal_delta - bid.est_gas_usd - l1_fee_usd;
        out.online_exec_fee_usd = Some((bid.est_gas_usd * 1e6).round() / 1e6);
        out.online_net_usd = Some((net_usd * 1e6).round() / 1e6);
        out.online_sim_gwei = Some((eff_gwei * 1e6).round() / 1e6);
        if net_usd >= cfg.execution.min_net_profit_usd {
            out.online_status = "通过".into();
        } else {
            out.online_status = "费用或净利未达标".into();
        }
    } else {
        // Aave V3 exact online process_aave logic!
        let acct_res = &results[proto_start];
        if !acct_res.success || acct_res.return_data.len() < 192 {
            out.change_reason = "aave_acct_fail".into();
            return out;
        }
        let Ok(acct) = decode_aave_user_account_data(&acct_res.return_data) else {
            out.change_reason = "aave_acct_decode_fail".into();
            return out;
        };
        out.online_hf = Some(acct.health_factor);
        out.online_debt_usd = Some(acct.total_debt_usd);
        if acct.health_factor >= 1.0 {
            out.online_status = "未达清算线".into();
            return out;
        }
        let close_factor = evaluate_aave_borrower("Base-AaveV3", &ev.borrower_hex, eval_block, 0.0, &acct, &cfg.lending)
            .map(|c| c.close_factor)
            .unwrap_or(if acct.health_factor < 0.95 || acct.total_debt_usd < 2000.0 { 1.0 } else { 0.5 });

        let user_cfg_word: Option<&[u8]> = if results[proto_start + 1].success && results[proto_start + 1].return_data.len() >= 32 {
            Some(&results[proto_start + 1].return_data)
        } else {
            None
        };

        let mut coll_list: Vec<(&AaveReserveInfo, u128, f64, f64)> = Vec::new();
        let mut debt_list: Vec<(&AaveReserveInfo, u128, f64, f64, u128)> = Vec::new();
        for (i, r) in aave_reserves.iter().enumerate() {
            let a_res = &results[proto_start + 2 + i * 3];
            let d_res = &results[proto_start + 2 + i * 3 + 1];
            let m_res = &results[proto_start + 2 + i * 3 + 2];
            let m_bal = if m_res.success && m_res.return_data.len() >= 32 {
                read_u128_word(&m_res.return_data, 0).unwrap_or(0)
            } else {
                0
            };
            let px = resolve_token_px(&r.symbol, r.is_stable, &usd_prices);
            if px <= 0.0 {
                continue;
            }
            let scale = 10f64.powi(r.decimals as i32);
            if a_res.success && a_res.return_data.len() >= 32 {
                let raw = read_u128_word(&a_res.return_data, 0).unwrap_or(0);
                let enabled_as_coll = user_cfg_word
                    .map(|w| aave_user_using_as_collateral(w, r.reserve_id))
                    .unwrap_or(true);
                if raw > 0 && enabled_as_coll {
                    let human = (raw as f64) / scale;
                    let usd = human * px;
                    if usd >= 50.0 {
                        coll_list.push((r, raw, human, usd));
                    }
                }
            }
            if d_res.success && d_res.return_data.len() >= 32 {
                let raw = read_u128_word(&d_res.return_data, 0).unwrap_or(0);
                if raw > 0 {
                    let human = (raw as f64) / scale;
                    let usd = human * px;
                    if usd >= 50.0 {
                        debt_list.push((r, raw, human, usd, m_bal));
                    }
                }
            }
        }
        coll_list.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal));
        debt_list.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal));
        out.aave_all_colls = coll_list.iter().map(|(r, _, _, u)| format!("{}:${:.0}", r.symbol, u)).collect();
        out.aave_all_debts = debt_list.iter().map(|(r, _, _, u, _)| format!("{}:${:.0}", r.symbol, u)).collect();

        let mut chosen = None;
        for &(c_meta, _, c_human, c_usd) in &coll_list {
            for &(d_meta, d_raw, _, d_usd, m_bal) in &debt_list {
                let plan = plan_aave_tiered_routes(
                    c_meta.asset,
                    d_meta.asset,
                    c_human,
                    c_usd,
                    d_raw,
                    d_usd,
                    close_factor,
                    c_meta.liq_bonus_bps,
                    m_bal,
                    pools,
                    &pool_states,
                );
                if !plan.routable.is_empty() {
                    chosen = Some((c_meta, d_meta, plan));
                    break;
                }
            }
            if chosen.is_some() {
                break;
            }
        }
        let Some((c_meta, d_meta, plan)) = chosen else {
            out.online_status = "无可用路由".into();
            out.change_reason = "no_routable_aave_pair".into();
            return out;
        };
        out.aave_chosen_pair = Some(format!("{}/{}", c_meta.symbol, d_meta.symbol));
        out.rejected_tiers = plan.rejected_reasons.clone();
        out.planned_tiers = plan
            .routable
            .iter()
            .map(|t| format!("{}[{}~${:.0}]", t.route.route_desc, t.label, t.target_usd))
            .collect();

        let d_px = resolve_token_px(&d_meta.symbol, d_meta.is_stable, &usd_prices);
        let d_scale = 10f64.powi(d_meta.decimals as i32);
        let aave_min_profit = ((cfg.execution.min_net_profit_usd / d_px) * d_scale).ceil().max(1.0) as u128;

        let mut best: Option<(u128, String, String, f64)> = None;
        let mut saw_insufficient = false;
        for t in &plan.routable {
            let cd = encode_liquidate_aave(
                &c_meta.asset,
                &d_meta.asset,
                &ev.borrower,
                t.debt_to_cover,
                t.use_morpho_fl,
                &t.route.steps,
                aave_min_profit,
            );
            let repay_usd = ((t.debt_to_cover as f64) / d_scale) * d_px;
            match rpc
                .eth_call_at(
                    Some(owner_hex),
                    liq_hex,
                    &cd,
                    Some(cfg.execution.gas_limit_aave),
                    eval_block,
                    Some(state_override),
                )
                .await
            {
                Ok(ret) if ret.len() >= 32 => {
                    let profit_raw = read_u128_word(&ret, 0).unwrap_or(0);
                    if profit_raw > 0 && best.as_ref().map(|b| profit_raw > b.0).unwrap_or(true) {
                        best = Some((profit_raw, t.route.route_desc.clone(), t.label.clone(), repay_usd));
                    }
                }
                Ok(_) => {
                    out.sim_errors.push(format!("{}:empty_ret", t.label));
                }
                Err(e) => {
                    let s = format!("{e:#}");
                    if s.contains("0x1a93b025") || s.to_lowercase().contains("insufficientprofit") {
                        saw_insufficient = true;
                    }
                    out.sim_errors.push(format!("{}({}):{}", t.label, t.route.route_desc, &s[..s.len().min(120)]));
                }
            }
        }
        let Some((profit_raw, best_route, best_tier, repay_usd)) = best else {
            out.online_status = if saw_insufficient { "利润不足".into() } else { "试算未通过".into() };
            return out;
        };
        let bal_delta = ((profit_raw as f64) / d_scale) * d_px;
        out.online_route = best_route;
        out.online_tier = best_tier;
        out.online_repay_usd = Some((repay_usd * 1e6).round() / 1e6);
        out.online_bal_delta_usd = Some((bal_delta * 1e6).round() / 1e6);
        let Some(bid) = compute_dynamic_gas_bid(
            bal_delta,
            basefee_wei,
            cfg.execution.gas_limit_aave,
            weth_usd,
            &cfg.execution,
        ) else {
            out.online_status = "费用或净利未达标".into();
            return out;
        };
        let eff_gwei = ((basefee_wei as u128 + bid.priority_fee_wei) as f64) / 1e9;
        let net_usd = bal_delta - bid.est_gas_usd - l1_fee_usd;
        out.online_exec_fee_usd = Some((bid.est_gas_usd * 1e6).round() / 1e6);
        out.online_net_usd = Some((net_usd * 1e6).round() / 1e6);
        out.online_sim_gwei = Some((eff_gwei * 1e6).round() / 1e6);
        if net_usd >= cfg.execution.min_net_profit_usd {
            out.online_status = "通过".into();
        } else {
            out.online_status = "费用或净利未达标".into();
        }
    }

    // Annotate change_reason vs CSV
    if out.online_status != sample.b1_result {
        out.change_reason = format!("STATUS_CHANGE: {} -> {}", sample.b1_result, out.online_status);
    } else if out.online_status == "通过" {
        let csv_n = sample.b1_net.unwrap_or(0.0);
        let onl_n = out.online_net_usd.unwrap_or(0.0);
        let diff = onl_n - csv_n;
        if diff.abs() > 1.0 || out.online_route != sample.b1_route {
            out.change_reason = format!(
                "DIFF(net:{:+.2} route:{} vs {} repay:{:.0} vs {:.0})",
                diff,
                out.online_route,
                sample.b1_route,
                out.online_repay_usd.unwrap_or(0.0),
                sample.b1_repay.unwrap_or(0.0)
            );
        } else {
            out.change_reason = "MATCH".into();
        }
    }
    out
}

#[derive(Debug, Clone, Serialize)]
struct Step2Timeline {
    row_num: usize,
    block: u64,
    log_index: u64,
    protocol: String,
    pair: String,
    tx_hash: String,
    borrower: String,
    tx_index: u64,
    csv_b50: String,
    csv_b5: String,
    csv_b1: String,
    csv_b1_net: Option<f64>,
    hf_b50: Option<f64>,
    first_liq_block: Option<u64>,
    hf_before_first_liq: Option<f64>,
    first_liq_hf: Option<f64>,
    first_pass_block: Option<u64>,
    first_pass_net_usd: Option<f64>,
    first_pass_route: String,
    last_pass_block: Option<u64>,
    pass_block_count: usize,
    b_minus_first_liq: Option<u64>,
    b_minus_first_pass: Option<u64>,
    max_cbbtc_price_move_pct_before_liq: f64,
    cbbtc_shock_block: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
struct P1GasRow {
    row_num: usize,
    block: u64,
    log_index: u64,
    protocol: String,
    pair: String,
    tx_hash: String,
    tx_index: u64,
    liq_logs_in_tx: usize,
    is_batch: bool,
    block_basefee_gwei: f64,
    orig_eff_gwei: f64,
    orig_tip_gwei: f64,
    sim_eff_gwei: f64,
    sim_tip_gwei: f64,
    orig_higher_than_sim: bool,
    csv_net_usd: f64,
    csv_bal_delta_usd: f64,
    gas_used: u64,
    l1_fee_usd: f64,
}

#[derive(Debug, Clone, Serialize)]
struct P1HealthyRow {
    row_num: usize,
    block: u64,
    log_index: u64,
    pair: String,
    tx_hash: String,
    tx_index: u64,
    tx_to: String,
    tx_selector: String,
    first_log_addr: String,
    first_log_topic0: String,
    logs_before_liq: Vec<String>,
    total_logs: usize,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = ShadowConfig::load(&cli.config)?;
    let pools = cfg.resolve_pools()?;
    let samples = load_samples_csv(&cli.csv)?;
    let rpc = ArchiveRpc::new(cli.rpc.clone(), cli.cache_dir.clone())?;

    let mc3_addr = parse_address(&cfg.network.multicall3_address)?;
    let mc3_hex = cfg.network.multicall3_address.to_lowercase();
    let morpho_proto = cfg.lending.protocols.iter().find(|p| p.kind == "morpho_blue").context("no morpho")?;
    let aave_proto = cfg.lending.protocols.iter().find(|p| p.kind == "aave_v3").context("no aave")?;
    let morpho_addr = parse_address(&morpho_proto.pool_address)?;
    let aave_addr = parse_address(&aave_proto.pool_address)?;
    let liq_hex = cfg.execution.liquidator_contract.to_lowercase();
    let owner_hex = cfg.execution.owner_address.to_lowercase();

    let deployed_code = rpc.eth_get_code(&liq_hex).await?;
    let state_override = json!({ liq_hex.clone(): { "code": deployed_code } });

    eprintln!(
        "Loaded {} CSV rows, {} pools, HyperLiquidator bytecode={} bytes, mode={}",
        samples.len(),
        pools.len(),
        deployed_code.len() / 2,
        cli.mode
    );

    if cli.mode == "step1" {
        // All cbBTC/USDC samples that are liquidatable at B-1 (44 pass + 43 non-pass controls = 87)
        let target_samples: Vec<CsvSample> = samples
            .into_iter()
            .filter(|s| (cli.all_pairs || s.pair == "cbBTC/USDC") && s.b1_result != "未达清算线")
            .collect();
        eprintln!("Step 1 target samples (liquidatable at B-1): {}", target_samples.len());

        // Preload Aave reserves at a representative Dec 5 block (66176065)
        let aave_reserves = load_aave_reserves(&rpc, &cfg, &mc3_hex, aave_addr, 66176065).await?;
        eprintln!("Loaded {} historical Aave V3 reserves", aave_reserves.len());

        let morpho_params_cache = Arc::new(Mutex::new(HashMap::new()));
        let results: Vec<Step1Outcome> = stream::iter(target_samples.into_iter())
            .map(|s| {
                let rpc = rpc.clone();
                let cfg = cfg.clone();
                let pools = pools.clone();
                let mc3_hex = mc3_hex.clone();
                let liq_hex = liq_hex.clone();
                let owner_hex = owner_hex.clone();
                let state_override = state_override.clone();
                let morpho_params_cache = morpho_params_cache.clone();
                let aave_reserves = aave_reserves.clone();
                async move {
                    let rcpt = match rpc.eth_get_receipt(&s.tx_hash).await {
                        Ok(r) => r,
                        Err(e) => {
                            eprintln!("receipt err row {}: {e}", s.row_num);
                            return Step1Outcome {
                                row_num: s.row_num,
                                block: s.block,
                                log_index: s.log_index,
                                protocol: s.protocol.clone(),
                                pair: s.pair.clone(),
                                tx_hash: s.tx_hash.clone(),
                                borrower: String::new(),
                                csv_status: s.b1_result.clone(),
                                csv_net_usd: s.b1_net,
                                csv_repay_usd: s.b1_repay,
                                csv_route: s.b1_route.clone(),
                                online_hf: None,
                                online_debt_usd: None,
                                online_status: "missing_state".into(),
                                online_route: String::new(),
                                online_tier: String::new(),
                                online_repay_usd: None,
                                online_bal_delta_usd: None,
                                online_exec_fee_usd: None,
                                online_l1_fee_usd: None,
                                online_net_usd: None,
                                online_sim_gwei: None,
                                planned_tiers: Vec::new(),
                                rejected_tiers: Vec::new(),
                                sim_errors: vec![format!("rcpt_err:{e}")],
                                cbbtc_pool_liq_summary: String::new(),
                                aave_chosen_pair: None,
                                aave_all_colls: Vec::new(),
                                aave_all_debts: Vec::new(),
                                change_reason: format!("rcpt_err:{e}"),
                            };
                        }
                    };
                    let ev = match extract_event_from_receipt(&rcpt, &s) {
                        Ok(ev) => ev,
                        Err(e) => {
                            eprintln!("extract err row {}: {e}", s.row_num);
                            return Step1Outcome {
                                row_num: s.row_num,
                                block: s.block,
                                log_index: s.log_index,
                                protocol: s.protocol.clone(),
                                pair: s.pair.clone(),
                                tx_hash: s.tx_hash.clone(),
                                borrower: String::new(),
                                csv_status: s.b1_result.clone(),
                                csv_net_usd: s.b1_net,
                                csv_repay_usd: s.b1_repay,
                                csv_route: s.b1_route.clone(),
                                online_hf: None,
                                online_debt_usd: None,
                                online_status: "missing_state".into(),
                                online_route: String::new(),
                                online_tier: String::new(),
                                online_repay_usd: None,
                                online_bal_delta_usd: None,
                                online_exec_fee_usd: None,
                                online_l1_fee_usd: None,
                                online_net_usd: None,
                                online_sim_gwei: None,
                                planned_tiers: Vec::new(),
                                rejected_tiers: Vec::new(),
                                sim_errors: vec![format!("extract_err:{e}")],
                                cbbtc_pool_liq_summary: String::new(),
                                aave_chosen_pair: None,
                                aave_all_colls: Vec::new(),
                                aave_all_debts: Vec::new(),
                                change_reason: format!("extract_err:{e}"),
                            };
                        }
                    };
                    evaluate_single_at_block(
                        &rpc,
                        &cfg,
                        &pools,
                        mc3_addr,
                        &mc3_hex,
                        morpho_addr,
                        aave_addr,
                        &liq_hex,
                        &owner_hex,
                        &state_override,
                        &morpho_params_cache,
                        &aave_reserves,
                        &s,
                        &ev,
                        s.block - 1,
                    )
                    .await
                }
            })
            .buffer_unordered(cli.concurrency)
            .collect()
            .await;

        let mut sorted = results;
        sorted.sort_by_key(|r| (r.block, r.log_index));

        // Print concise summary to stdout
        let csv_pass_morpho: Vec<_> = sorted.iter().filter(|r| r.protocol == "Morpho" && r.csv_status == "通过").collect();
        let csv_pass_aave: Vec<_> = sorted.iter().filter(|r| r.protocol == "Aave V3" && r.csv_status == "通过").collect();
        let onl_pass_from_csv_morpho: Vec<_> = csv_pass_morpho.iter().filter(|r| r.online_status == "通过").collect();
        let onl_pass_from_csv_aave: Vec<_> = csv_pass_aave.iter().filter(|r| r.online_status == "通过").collect();
        let csv_fail: Vec<_> = sorted.iter().filter(|r| r.csv_status != "通过").collect();
        let newly_passing: Vec<_> = csv_fail.iter().filter(|r| r.online_status == "通过").collect();

        let csv_sum_m: f64 = csv_pass_morpho.iter().filter_map(|r| r.csv_net_usd).sum();
        let onl_sum_m: f64 = onl_pass_from_csv_morpho.iter().filter_map(|r| r.online_net_usd).sum();
        let csv_sum_a: f64 = csv_pass_aave.iter().filter_map(|r| r.csv_net_usd).sum();
        let onl_sum_a: f64 = onl_pass_from_csv_aave.iter().filter_map(|r| r.online_net_usd).sum();
        let new_sum: f64 = newly_passing.iter().filter_map(|r| r.online_net_usd).sum();

        println!("=== P0 STEP 1 SUMMARY (EXACT ONLINE RUST ENGINE @ B-1) ===");
        println!(
            "Morpho CSV-Pass: {}/{} passed online | CSV sum=${:.2} vs Online sum=${:.2}",
            onl_pass_from_csv_morpho.len(),
            csv_pass_morpho.len(),
            csv_sum_m,
            onl_sum_m
        );
        println!(
            "Aave   CSV-Pass: {}/{} passed online | CSV sum=${:.2} vs Online sum=${:.2}",
            onl_pass_from_csv_aave.len(),
            csv_pass_aave.len(),
            csv_sum_a,
            onl_sum_a
        );
        println!(
            "Non-pass controls ({} rows): {} newly passed online (sum=${:.2})",
            csv_fail.len(),
            newly_passing.len(),
            new_sum
        );
        println!("\n--- DIVERGENT OR TOP CASES ---");
        for r in &sorted {
            if r.online_status != r.csv_status
                || r.block == 65502082
                || (r.csv_net_usd.unwrap_or(0.0) - r.online_net_usd.unwrap_or(0.0)).abs() > 1.0
                || r.protocol == "Aave V3"
            {
                println!(
                    "row={} blk={} log={} {} | CSV={} (${:.2} repay=${:.0} {}) -> ONLINE={} (${:.2} repay=${:.0} {} [{}]) | {}",
                    r.row_num,
                    r.block,
                    r.log_index,
                    r.protocol,
                    r.csv_status,
                    r.csv_net_usd.unwrap_or(0.0),
                    r.csv_repay_usd.unwrap_or(0.0),
                    r.csv_route,
                    r.online_status,
                    r.online_net_usd.unwrap_or(0.0),
                    r.online_repay_usd.unwrap_or(0.0),
                    r.online_route,
                    r.online_tier,
                    r.change_reason
                );
                if !r.rejected_tiers.is_empty() || !r.sim_errors.is_empty() {
                    println!(
                        "   planned={:?} rejected={:?} errs={:?} aave_pair={:?} colls={:?} debts={:?}",
                        r.planned_tiers,
                        r.rejected_tiers,
                        r.sim_errors,
                        r.aave_chosen_pair,
                        r.aave_all_colls,
                        r.aave_all_debts
                    );
                }
            }
        }

        if let Some(out_path) = cli.out {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&out_path, serde_json::to_string_pretty(&sorted)?)?;
            eprintln!("Wrote Step 1 JSON to {}", out_path.display());
        }
    } else if cli.mode == "step2" {
        // All cbBTC/USDC samples that passed at B-50, B-5, or B-1 (51 rows, covers all 44 B-1 pass + all 36 B-5!=B-1!)
        let target_samples: Vec<CsvSample> = samples
            .into_iter()
            .filter(|s| {
                s.pair == "cbBTC/USDC"
                    && (s.b1_result == "通过" || s.b5_result == "通过" || s.b50_result == "通过")
            })
            .collect();
        eprintln!("Step 2 timeline targets (any pass B-50/B-5/B-1 cbBTC/USDC): {}", target_samples.len());
        let aave_reserves = load_aave_reserves(&rpc, &cfg, &mc3_hex, aave_addr, 66176065).await?;
        let morpho_params_cache = Arc::new(Mutex::new(HashMap::new()));

        // Step 2a: extract all receipts/events first
        let mut items: Vec<(CsvSample, ExtractedEvent)> = Vec::new();
        for s in target_samples {
            let rcpt = rpc.eth_get_receipt(&s.tx_hash).await?;
            let ev = extract_event_from_receipt(&rcpt, &s)?;
            items.push((s, ev));
        }

        // Preload Morpho market params for cbBTC/USDC
        for (s, ev) in &items {
            if s.protocol == "Morpho" {
                let mid = ev.market_id.unwrap();
                if !morpho_params_cache.lock().await.contains_key(&mid) {
                    let cd = encode_morpho_id_to_market_params(&mid);
                    let raw = rpc
                        .eth_call_at(None, &format_address(&morpho_addr), &cd, None, s.block - 1, None)
                        .await?;
                    let mp = decode_morpho_market_params(&raw)?;
                    morpho_params_cache.lock().await.insert(mid, mp);
                }
            }
        }

        // For each item, scan B-50..=B-1 block-by-block!
        // First collect ALL needed (block -> list of item indices) so each block's pool/market read is done ONCE!
        let mut block_to_items: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
        for (idx, (s, _)) in items.iter().enumerate() {
            for b in (s.block - 50)..s.block {
                block_to_items.entry(b).or_default().push(idx);
            }
        }
        eprintln!("Scanning {} unique blocks across {} positions...", block_to_items.len(), items.len());

        // Focus pool reads on cbBTC & WETH pools (indices needed for cbBTC/USDC routing & ETH/USD gas price!)
        let relevant_pool_ids: Vec<usize> = pools
            .iter()
            .filter(|p| {
                let s0 = p.token0.symbol.as_str();
                let s1 = p.token1.symbol.as_str();
                matches!(s0, "cbBTC" | "WETH" | "USDC") && matches!(s1, "cbBTC" | "WETH" | "USDC")
            })
            .map(|p| p.id)
            .collect();
        let relevant_pools: Vec<ResolvedPool> = relevant_pool_ids.iter().map(|&id| pools[id].clone()).collect();
        let cbbtc_mkt_id = items
            .iter()
            .find(|(s, _)| s.protocol == "Morpho")
            .and_then(|(_, ev)| ev.market_id)
            .unwrap();
        let cbbtc_mp = morpho_params_cache.lock().await.get(&cbbtc_mkt_id).copied().unwrap();

        #[derive(Debug, Clone)]
        struct BlockPosState {
            basefee_wei: u64,
            weth_usd: f64,
            cbbtc_pool_px: f64,
            pool_states: HashMap<usize, PoolState>,
            pos_hf: HashMap<usize, (f64, f64, u128, u128)>, // idx -> (hf, debt_usd, shares_raw, coll_raw)
        }

        let items_arc = Arc::new(items);
        let block_entries: Vec<(u64, Vec<usize>)> = block_to_items.into_iter().collect();
        let block_states_vec: Vec<(u64, Result<BlockPosState>)> = stream::iter(block_entries.into_iter())
            .map(|(blk, idxs)| {
                let rpc = rpc.clone();
                let cfg = cfg.clone();
                let relevant_pools = relevant_pools.clone();
                let mc3_hex = mc3_hex.clone();
                let items_arc = items_arc.clone();
                async move {
                    let mut calls = Vec::with_capacity(2 + relevant_pools.len() * 2 + 3 + idxs.len());
                    calls.push(Call3 { target: mc3_addr, allow_failure: true, call_data: SEL_GET_BLOCK_NUMBER.to_vec() });
                    calls.push(Call3 { target: mc3_addr, allow_failure: true, call_data: SEL_GET_BASEFEE.to_vec() });
                    let p_start = calls.len();
                    for p in &relevant_pools {
                        let sel = if p.kind == "algebra" { SEL_GLOBAL_STATE } else { SEL_SLOT0 };
                        calls.push(Call3 { target: p.address, allow_failure: true, call_data: sel.to_vec() });
                        calls.push(Call3 { target: p.address, allow_failure: true, call_data: SEL_LIQUIDITY.to_vec() });
                    }
                    let m_start = calls.len();
                    calls.extend(market_calls(morpho_addr, &cbbtc_mkt_id, &cbbtc_mp));
                    let pos_start = calls.len();
                    for &idx in &idxs {
                        let (s, ev) = &items_arc[idx];
                        if s.protocol == "Morpho" {
                            calls.push(Call3 {
                                target: morpho_addr,
                                allow_failure: true,
                                call_data: encode_morpho_position(&cbbtc_mkt_id, &ev.borrower),
                            });
                        } else {
                            calls.push(Call3 {
                                target: aave_addr,
                                allow_failure: true,
                                call_data: encode_get_user_account_data(&ev.borrower),
                            });
                        }
                    }
                    let res = match rpc.multicall3_at(&mc3_hex, &calls, blk).await {
                        Ok(r) => r,
                        Err(e) => return (blk, Err(e)),
                    };
                    let basefee_wei = if res[1].success && res[1].return_data.len() >= 32 {
                        read_u64_word(&res[1].return_data, 0).unwrap_or(0)
                    } else {
                        0
                    };
                    let mut pool_states = HashMap::new();
                    for (i, p) in relevant_pools.iter().enumerate() {
                        let rs = &res[p_start + i * 2];
                        let rl = &res[p_start + i * 2 + 1];
                        if !rs.success || !rl.success || rl.return_data.len() < 32 {
                            continue;
                        }
                        if let (Ok(s0), Ok(liq)) = (decode_slot0(&rs.return_data, p.kind == "algebra"), read_u128_word(&rl.return_data, 0)) {
                            if let Some(st) = PoolState::from_raw(p, blk, s0.sqrt_price_x96, s0.tick, liq, s0.dynamic_fee_bps) {
                                pool_states.insert(p.id, st);
                            }
                        }
                    }
                    let usd_prices = build_usd_prices(&cfg.tokens, &relevant_pools, &pool_states, &HashMap::new());
                    let weth_usd = usd_prices.get("WETH").copied().unwrap_or(3400.0);
                    let cbbtc_pool_px = usd_prices.get("cbBTC").copied().unwrap_or(0.0);
                    let mkt = AccruedMarket::decode(&res[m_start..m_start + 3]).ok();
                    let mut pos_hf = HashMap::new();
                    for (k, &idx) in idxs.iter().enumerate() {
                        let (s, _) = &items_arc[idx];
                        let pr = &res[pos_start + k];
                        if !pr.success {
                            continue;
                        }
                        if s.protocol == "Morpho" {
                            if let (Some(ref m), Ok(pos)) = (&mkt, decode_morpho_position(&pr.return_data)) {
                                if pos.borrow_shares_raw > 0 && pos.collateral_raw > 0 {
                                    if let Ok((debt_raw, _, hf)) = m.health(&pos, cbbtc_mp.lltv_raw) {
                                        pos_hf.insert(idx, (hf, debt_raw / 1e6, pos.borrow_shares_raw, pos.collateral_raw));
                                    }
                                }
                            }
                        } else if pr.return_data.len() >= 192 {
                            if let Ok(acct) = decode_aave_user_account_data(&pr.return_data) {
                                pos_hf.insert(idx, (acct.health_factor, acct.total_debt_usd, 0, 0));
                            }
                        }
                    }
                    (
                        blk,
                        Ok(BlockPosState {
                            basefee_wei,
                            weth_usd,
                            cbbtc_pool_px,
                            pool_states,
                            pos_hf,
                        }),
                    )
                }
            })
            .buffer_unordered(cli.concurrency)
            .collect()
            .await;

        let mut block_map: HashMap<u64, BlockPosState> = HashMap::new();
        let mut blk_errs = 0usize;
        for (blk, r) in block_states_vec {
            match r {
                Ok(st) => {
                    block_map.insert(blk, st);
                }
                Err(_) => blk_errs += 1,
            }
        }
        eprintln!("Scanned {}/{} blocks ({} errors). Now simulating exact pass blocks...", block_map.len(), block_map.len() + blk_errs, blk_errs);

        // Now for each item, find first_liq_block and simulate eth_call on every block where HF < 1.0!
        let block_map_arc = Arc::new(block_map);
        let timelines: Vec<(Step2Timeline, Vec<(u64, f64, bool, f64)>)> = stream::iter(0..items_arc.len())
            .map(|idx| {
                let rpc = rpc.clone();
                let cfg = cfg.clone();
                let pools = pools.clone();
                let mc3_hex = mc3_hex.clone();
                let liq_hex = liq_hex.clone();
                let owner_hex = owner_hex.clone();
                let state_override = state_override.clone();
                let morpho_params_cache = morpho_params_cache.clone();
                let aave_reserves = aave_reserves.clone();
                let items_arc = items_arc.clone();
                let block_map_arc = block_map_arc.clone();
                async move {
                    let (s, ev) = &items_arc[idx];
                    let mut first_liq_block = None;
                    let mut hf_before_first_liq = None;
                    let mut first_liq_hf = None;
                    let mut hf_b50 = None;
                    let mut first_pass_block = None;
                    let mut first_pass_net_usd = None;
                    let mut first_pass_route = String::new();
                    let mut last_pass_block = None;
                    let mut pass_block_count = 0usize;
                    let mut prev_hf = None;
                    let mut base_cbbtc_px = 0.0;
                    let mut max_move_pct = 0.0f64;
                    let mut shock_blk = None;
                    // per-block record: (block, hf, passed, net_usd)
                    let mut per_block: Vec<(u64, f64, bool, f64)> = Vec::new();

                    for b in (s.block - 50)..s.block {
                        let Some(bst) = block_map_arc.get(&b) else { continue };
                        if base_cbbtc_px <= 0.0 && bst.cbbtc_pool_px > 0.0 {
                            base_cbbtc_px = bst.cbbtc_pool_px;
                        } else if base_cbbtc_px > 0.0 && bst.cbbtc_pool_px > 0.0 {
                            let mv = ((bst.cbbtc_pool_px - base_cbbtc_px).abs() / base_cbbtc_px) * 100.0;
                            if mv > max_move_pct {
                                max_move_pct = mv;
                            }
                            if shock_blk.is_none() && mv >= cfg.lending.oracle_shock_trigger_pct {
                                shock_blk = Some(b);
                            }
                        }
                        let Some(&(hf, debt_usd, shares_raw, coll_raw)) = bst.pos_hf.get(&idx) else { continue };
                        if b == s.block - 50 {
                            hf_b50 = Some(hf);
                        }
                        if hf < 1.0 && first_liq_block.is_none() {
                            first_liq_block = Some(b);
                            hf_before_first_liq = prev_hf;
                            first_liq_hf = Some(hf);
                        }
                        prev_hf = Some(hf);

                        let mut passed = false;
                        let mut net_val = 0.0;
                        if hf < 1.0 {
                            if s.protocol == "Morpho" {
                                let coll_human = (coll_raw as f64) / 1e8;
                                let plan = plan_morpho_tiered_routes_with_hf(
                                    cbbtc_mp.collateral_token,
                                    cbbtc_mp.loan_token,
                                    shares_raw,
                                    coll_raw,
                                    coll_human,
                                    debt_usd,
                                    hf,
                                    &pools,
                                    &bst.pool_states,
                                );
                                let min_profit_raw = (cfg.execution.min_net_profit_usd * 1e6).ceil() as u128;
                                let l1_fee_usd = ((ev.l1_fee_wei as f64) / 1e18) * bst.weth_usd;
                                let mut best: Option<(u128, String)> = None;
                                for t in &plan.routable {
                                    let cd = encode_liquidate_morpho(
                                        &cbbtc_mp,
                                        &ev.borrower,
                                        t.seized_assets,
                                        t.repaid_shares,
                                        &t.route.steps,
                                        min_profit_raw,
                                    );
                                    if let Ok(ret) = rpc
                                        .eth_call_at(
                                            Some(&owner_hex),
                                            &liq_hex,
                                            &cd,
                                            Some(cfg.execution.gas_limit_morpho),
                                            b,
                                            Some(&state_override),
                                        )
                                        .await
                                    {
                                        if ret.len() >= 32 {
                                            let pr = read_u128_word(&ret, 0).unwrap_or(0);
                                            if pr > 0 && best.as_ref().map(|x| pr > x.0).unwrap_or(true) {
                                                best = Some((pr, format!("{} [{}]", t.route.route_desc, t.label)));
                                            }
                                        }
                                    }
                                }
                                if let Some((pr, route_str)) = best {
                                    let gross = (pr as f64) / 1e6;
                                    if let Some(bid) = compute_dynamic_gas_bid(
                                        gross,
                                        bst.basefee_wei,
                                        cfg.execution.gas_limit_morpho,
                                        bst.weth_usd,
                                        &cfg.execution,
                                    ) {
                                        let net = gross - bid.est_gas_usd - l1_fee_usd;
                                        if net >= cfg.execution.min_net_profit_usd {
                                            passed = true;
                                            net_val = net;
                                            pass_block_count += 1;
                                            last_pass_block = Some(b);
                                            if first_pass_block.is_none() {
                                                first_pass_block = Some(b);
                                                first_pass_net_usd = Some((net * 100.0).round() / 100.0);
                                                first_pass_route = route_str;
                                            }
                                        }
                                    }
                                }
                            } else {
                                // Aave: call full evaluate_single_at_block on liquidatable block
                                let res = evaluate_single_at_block(
                                    &rpc,
                                    &cfg,
                                    &pools,
                                    mc3_addr,
                                    &mc3_hex,
                                    morpho_addr,
                                    aave_addr,
                                    &liq_hex,
                                    &owner_hex,
                                    &state_override,
                                    &morpho_params_cache,
                                    &aave_reserves,
                                    s,
                                    ev,
                                    b,
                                )
                                .await;
                                if res.online_status == "通过" {
                                    passed = true;
                                    net_val = res.online_net_usd.unwrap_or(0.0);
                                    pass_block_count += 1;
                                    last_pass_block = Some(b);
                                    if first_pass_block.is_none() {
                                        first_pass_block = Some(b);
                                        first_pass_net_usd = res.online_net_usd;
                                        first_pass_route = format!("{} [{}]", res.online_route, res.online_tier);
                                    }
                                }
                            }
                        }
                        per_block.push((b, hf, passed, net_val));
                    }

                    let tl = Step2Timeline {
                        row_num: s.row_num,
                        block: s.block,
                        log_index: s.log_index,
                        protocol: s.protocol.clone(),
                        pair: s.pair.clone(),
                        tx_hash: s.tx_hash.clone(),
                        borrower: ev.borrower_hex.clone(),
                        tx_index: ev.tx_index,
                        csv_b50: s.b50_result.clone(),
                        csv_b5: s.b5_result.clone(),
                        csv_b1: s.b1_result.clone(),
                        csv_b1_net: s.b1_net,
                        hf_b50,
                        first_liq_block,
                        hf_before_first_liq,
                        first_liq_hf,
                        first_pass_block,
                        first_pass_net_usd,
                        first_pass_route,
                        last_pass_block,
                        pass_block_count,
                        b_minus_first_liq: first_liq_block.map(|fb| s.block - fb),
                        b_minus_first_pass: first_pass_block.map(|fb| s.block - fb),
                        max_cbbtc_price_move_pct_before_liq: (max_move_pct * 1000.0).round() / 1000.0,
                        cbbtc_shock_block: shock_blk,
                    };
                    (tl, per_block)
                }
            })
            .buffer_unordered(cli.concurrency)
            .collect()
            .await;

        let mut sorted = timelines;
        sorted.sort_by_key(|(t, _)| (t.block, t.log_index));

        println!("=== P0 STEP 2 BLOCK-BY-BLOCK TIMELINE (cbBTC/USDC) ===");
        let mut with_pass = 0usize;
        let mut b_minus_pass_vals: Vec<u64> = Vec::new();
        let mut b_minus_liq_vals: Vec<u64> = Vec::new();
        for (t, _) in &sorted {
            if let Some(d) = t.b_minus_first_pass {
                with_pass += 1;
                b_minus_pass_vals.push(d);
            }
            if let Some(d) = t.b_minus_first_liq {
                b_minus_liq_vals.push(d);
            }
            println!(
                "row={:<3} blk={} {} bor={} | B-5={} B-1={} | firstLiq=B-{:?} (preHF={:.5} -> {:.5}) | firstPass=B-{:?} (cnt={} net=${:.2}) | shockB={:?}",
                t.row_num,
                t.block,
                t.protocol,
                &t.borrower[..10],
                t.csv_b5,
                t.csv_b1,
                t.b_minus_first_liq,
                t.hf_before_first_liq.unwrap_or(0.0),
                t.first_liq_hf.unwrap_or(0.0),
                t.b_minus_first_pass,
                t.pass_block_count,
                t.first_pass_net_usd.unwrap_or(0.0),
                t.cbbtc_shock_block.map(|sb| t.block as i64 - sb as i64),
            );
        }
        b_minus_pass_vals.sort();
        b_minus_liq_vals.sort();
        println!(
            "\nSummary: {}/{} positions had >=1 passing block in [B-50, B-1]",
            with_pass,
            sorted.len()
        );
        if !b_minus_liq_vals.is_empty() {
            println!(
                "Lead time first_liq (blocks before B): min={} p25={} p50={} p75={} max={}",
                b_minus_liq_vals[0],
                b_minus_liq_vals[b_minus_liq_vals.len() / 4],
                b_minus_liq_vals[b_minus_liq_vals.len() / 2],
                b_minus_liq_vals[(b_minus_liq_vals.len() * 3) / 4],
                b_minus_liq_vals[b_minus_liq_vals.len() - 1]
            );
        }
        if !b_minus_pass_vals.is_empty() {
            println!(
                "Lead time first_pass (blocks before B): min={} p25={} p50={} p75={} max={}",
                b_minus_pass_vals[0],
                b_minus_pass_vals[b_minus_pass_vals.len() / 4],
                b_minus_pass_vals[b_minus_pass_vals.len() / 2],
                b_minus_pass_vals[(b_minus_pass_vals.len() * 3) / 4],
                b_minus_pass_vals[b_minus_pass_vals.len() - 1]
            );
        }

        // Evaluate trigger strategies (averaged over phase offsets for periodic polls!)
        // Base block = 200ms. Assume measured hot_poll=28ms + pool_sync=30ms + sim=25ms = 83ms (< 1 block!)
        // So if discovered on block `b`, tx is ready before block `b+1`, which beats opponent at `B` iff `b <= B - 1` (or strict `b <= B - 2` if 1-block propagation buffer).
        let payload: Vec<Value> = sorted
            .iter()
            .map(|(t, pb)| {
                json!({
                    "timeline": t,
                    "blocks": pb.iter().map(|(b, hf, p, net)| json!({"b": b, "hf": hf, "pass": p, "net": net})).collect::<Vec<_>>(),
                })
            })
            .collect();
        if let Some(out_path) = cli.out {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&out_path, serde_json::to_string_pretty(&payload)?)?;
            eprintln!("Wrote Step 2 JSON to {}", out_path.display());
        }
    } else if cli.mode == "p1" {
        // P1a: All 52 B-1 passing samples -> split baseFee vs priorityFee, single vs batch
        let pass52: Vec<CsvSample> = samples.iter().filter(|s| s.b1_result == "通过").cloned().collect();
        let healthy6: Vec<CsvSample> = samples
            .iter()
            .filter(|s| s.pretx_replay == "协议判定健康")
            .cloned()
            .collect();
        eprintln!("P1 audit: {} B-1 passing samples + {} healthy-before-tx samples", pass52.len(), healthy6.len());

        let mut gas_rows: Vec<P1GasRow> = Vec::new();
        for s in &pass52 {
            let rcpt = rpc.eth_get_receipt(&s.tx_hash).await?;
            let blk = rpc.eth_get_block(s.block).await?;
            let ev = extract_event_from_receipt(&rcpt, s)?;
            let bf_wei = parse_hex_u128(blk.get("baseFeePerGas"));
            let bf_gwei = (bf_wei as f64) / 1e9;
            let orig_eff = (ev.eff_gas_price_wei as f64) / 1e9;
            let orig_tip = (orig_eff - bf_gwei).max(0.0);
            let sim_eff = s.b1_sim_gwei.unwrap_or(0.0);
            let sim_tip = (sim_eff - bf_gwei).max(0.0);
            gas_rows.push(P1GasRow {
                row_num: s.row_num,
                block: s.block,
                log_index: s.log_index,
                protocol: s.protocol.clone(),
                pair: s.pair.clone(),
                tx_hash: s.tx_hash.clone(),
                tx_index: ev.tx_index,
                liq_logs_in_tx: ev.liq_logs_in_tx,
                is_batch: ev.liq_logs_in_tx > 1,
                block_basefee_gwei: (bf_gwei * 1e6).round() / 1e6,
                orig_eff_gwei: (orig_eff * 1e6).round() / 1e6,
                orig_tip_gwei: (orig_tip * 1e6).round() / 1e6,
                sim_eff_gwei: (sim_eff * 1e6).round() / 1e6,
                sim_tip_gwei: (sim_tip * 1e6).round() / 1e6,
                orig_higher_than_sim: orig_eff > sim_eff,
                csv_net_usd: s.b1_net.unwrap_or(0.0),
                csv_bal_delta_usd: s.b1_bal_delta.unwrap_or(0.0),
                gas_used: ev.gas_used,
                l1_fee_usd: s.b1_l1_fee.unwrap_or(0.0),
            });
        }

        let mut healthy_rows: Vec<P1HealthyRow> = Vec::new();
        for s in &healthy6 {
            let rcpt = rpc.eth_get_receipt(&s.tx_hash).await?;
            let tx = rpc.eth_get_tx(&s.tx_hash).await?;
            let tx_index = parse_hex_u64(rcpt.get("transactionIndex"));
            let tx_to = tx.get("to").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
            let input = tx.get("input").and_then(|v| v.as_str()).unwrap_or("");
            let tx_selector = input[..input.len().min(10)].to_string();
            let logs = rcpt.get("logs").and_then(|v| v.as_array()).cloned().unwrap_or_default();
            let first_log_addr = logs.first().and_then(|l| l.get("address")).and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
            let first_log_topic0 = logs.first().and_then(|l| l.get("topics")).and_then(|v| v.as_array()).and_then(|a| a.first()).and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
            let mut logs_before_liq = Vec::new();
            for l in &logs {
                let li = parse_hex_u64(l.get("logIndex"));
                let addr = l.get("address").and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
                let t0 = l.get("topics").and_then(|v| v.as_array()).and_then(|a| a.first()).and_then(|v| v.as_str()).unwrap_or("").to_lowercase();
                if li <= s.log_index {
                    logs_before_liq.push(format!("log#{} addr={} t0={}", li, addr, &t0[..t0.len().min(10)]));
                }
            }
            healthy_rows.push(P1HealthyRow {
                row_num: s.row_num,
                block: s.block,
                log_index: s.log_index,
                pair: s.pair.clone(),
                tx_hash: s.tx_hash.clone(),
                tx_index,
                tx_to,
                tx_selector,
                first_log_addr,
                first_log_topic0,
                logs_before_liq,
                total_logs: logs.len(),
            });
        }

        let higher: Vec<_> = gas_rows.iter().filter(|r| r.orig_higher_than_sim).collect();
        let higher_single = higher.iter().filter(|r| !r.is_batch).count();
        let higher_batch = higher.iter().filter(|r| r.is_batch).count();
        println!("=== P1 GAS DECOMPOSITION (52 B-1 passing samples) ===");
        println!(
            "orig_eff > sim_eff: {}/52 (single-liq={}, batch-liq={})",
            higher.len(),
            higher_single,
            higher_batch
        );
        let mut single_tips: Vec<f64> = gas_rows.iter().filter(|r| !r.is_batch).map(|r| r.orig_tip_gwei).collect();
        let mut batch_tips: Vec<f64> = gas_rows.iter().filter(|r| r.is_batch).map(|r| r.orig_tip_gwei).collect();
        single_tips.sort_by(|a, b| a.total_cmp(b));
        batch_tips.sort_by(|a, b| a.total_cmp(b));
        if !single_tips.is_empty() {
            println!(
                "Single-liq ({} rows) orig priority tip gwei: p25={:.3} p50={:.3} p75={:.3} max={:.3}",
                single_tips.len(),
                single_tips[single_tips.len() / 4],
                single_tips[single_tips.len() / 2],
                single_tips[(single_tips.len() * 3) / 4],
                single_tips[single_tips.len() - 1]
            );
        }
        if !batch_tips.is_empty() {
            println!(
                "Batch-liq  ({} rows) orig priority tip gwei: p25={:.3} p50={:.3} p75={:.3} max={:.3}",
                batch_tips.len(),
                batch_tips[batch_tips.len() / 4],
                batch_tips[batch_tips.len() / 2],
                batch_tips[(batch_tips.len() * 3) / 4],
                batch_tips[batch_tips.len() - 1]
            );
        }
        println!("\n=== P1 HEALTHY-BEFORE-TX (6 samples) ===");
        for h in &healthy_rows {
            println!(
                "row={} blk={} {} txIdx={} to={} sel={} totalLogs={} | before_liq={:?}",
                h.row_num, h.block, h.pair, h.tx_index, h.tx_to, h.tx_selector, h.total_logs, h.logs_before_liq
            );
        }

        if let Some(out_path) = cli.out {
            if let Some(parent) = out_path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let obj = json!({ "gas_rows": gas_rows, "healthy_rows": healthy_rows });
            std::fs::write(&out_path, serde_json::to_string_pretty(&obj)?)?;
            eprintln!("Wrote P1 JSON to {}", out_path.display());
        }
    }

    Ok(())
}
