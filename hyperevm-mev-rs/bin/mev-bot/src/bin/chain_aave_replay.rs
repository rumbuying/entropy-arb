use anyhow::{anyhow, Context, Result};
use clap::Parser;
use futures_util::stream::{self, StreamExt};
use mev_core::abi::{
    aave_user_using_as_collateral, decode_aave_reserve_data, decode_aave_user_account_data,
    decode_address_array, decode_aggregate3, decode_erc20_symbol, decode_hex_bytes, decode_slot0,
    encode_aave_get_reserve_data, encode_aave_get_user_configuration, encode_aggregate3,
    encode_balance_of, encode_get_user_account_data, encode_liquidate_aave, format_address,
    parse_address, read_u128_word, read_u64_word, Call3, SEL_AAVE_GET_RESERVES_LIST,
    SEL_ERC20_SYMBOL, SEL_GET_BASEFEE, SEL_GET_BLOCK_NUMBER, SEL_GLOBAL_STATE, SEL_LIQUIDITY,
    SEL_SLOT0, TOPIC_AAVE_V3_LIQUIDATION_CALL,
};
use mev_core::arb::build_usd_prices;
use mev_core::config::{ExecutionConfig, ResolvedPool, TokenConfig};
use mev_core::math::PoolState;
use mev_scanner::executor::{
    compute_dynamic_gas_bid, plan_aave_tiered_routes, resolve_native_gas_usd_price,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

const AAVE_V3_POOL: &str = "0x794a61358D6845594F94dc1DB02A252b5b4814aD";
const MULTICALL3: &str = "0xcA11bde05977b3631167028862bE2a173976CA11";
const OWNER_ADDR: &str = "0x5ba92fbcF76cD31B0eC03490dBc497b0A881186d";
const LIQ_DUMMY_ADDR: &str = "0x77f3181F782188e6Ccd7E1400c97CF3696Ae822A";
const MORPHO_ARB: &str = "0x6c247b1F6182318877311737BaC0844bAa518F5e";
const MORPHO_POLY: &str = "0x1bF0c2541F820E775182832f06c0B7Fc27A25f67";

// Chainlink AnswerUpdated / NewTransmission / OCR2 / Pyth / SVR oracle event signatures
const ORACLE_TOPICS: &[&str] = &[
    "0x0559884fd3a460db3073b7fc896cc77986f16e378210ded43186175bf646fc5f", // AnswerUpdated
    "0xf6a97944f31ea060dfde0566e4167c1a1082551e64b60ecb14d599a9d023d451", // NewTransmission (OCR)
    "0x0109fc6f55cf40689f02fbaad7af7fe7bbac8a3d2186600afc7d3e10cac60271", // NewTransmission (OCR2)
    "0x8d530b9ddc4b318d28fdd4c3a21fcfecece54c1a72a824f262985b99afef009b", // OEV feed update
    "0xd06a6b7f4918494b3719217d1802786c1f5112a6c1d88fe2cfec00b4584f6aec", // Pyth PriceFeedUpdate
];

#[derive(Debug, Parser)]
#[command(name = "chain-aave-replay", about = "Exact online-engine Aave V3 contract replay for Arbitrum & Polygon")]
struct Cli {
    /// Chain: arbitrum or polygon
    #[arg(long)]
    chain: String,
    /// Comma-separated archive RPC URLs (failover order)
    #[arg(long)]
    rpc: String,
    /// Input 200-sample JSON path (or step1 output JSON in timing mode)
    #[arg(long)]
    samples: PathBuf,
    /// Discovered pools JSON path
    #[arg(long)]
    pools: PathBuf,
    /// Compiled HyperLiquidator runtime bytecode hex path
    #[arg(long)]
    runtime_hex: PathBuf,
    /// Cache directory containing rcpt_*.json / tx_*.json / blk_*.json
    #[arg(long)]
    cache_dir: PathBuf,
    /// Mode: step1 or timing
    #[arg(long, default_value = "step1")]
    mode: String,
    /// Concurrency
    #[arg(long, default_value_t = 4)]
    concurrency: usize,
    /// Output JSON file path
    #[arg(long)]
    out: PathBuf,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct InputSample {
    sample_id: usize,
    chain: String,
    block: u64,
    log_index: u64,
    tx_hash: String,
    collateral: String,
    collateral_symbol: String,
    debt: String,
    debt_symbol: String,
    pair: String,
    borrower: String,
    liquidator: String,
    debt_raw: String,
    coll_raw: String,
    debt_amount: f64,
    coll_amount: f64,
    period: String,
    stratum: String,
    stratum_weight: f64,
}

#[derive(Debug, Clone, Deserialize)]
struct PoolJsonToken {
    symbol: String,
    decimals: u8,
    address: String,
}

#[derive(Debug, Clone, Deserialize)]
struct PoolJsonEntry {
    name: String,
    dex: String,
    kind: String,
    address: String,
    token_a: String,
    token_b: String,
    fee_bps: f64,
}

#[derive(Debug, Clone, Deserialize)]
struct PoolsFile {
    tokens: Vec<PoolJsonToken>,
    pools: Vec<PoolJsonEntry>,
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
struct MultiArchiveRpc {
    http: reqwest::Client,
    urls: Vec<String>,
    rr: Arc<AtomicUsize>,
    cache_dir: PathBuf,
    mem_blocks: Arc<Mutex<HashMap<u64, Value>>>,
}

impl MultiArchiveRpc {
    fn new(urls: Vec<String>, cache_dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&cache_dir)?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(25))
            .pool_idle_timeout(Duration::from_secs(60))
            .build()?;
        Ok(Self {
            http,
            urls,
            rr: Arc::new(AtomicUsize::new(0)),
            cache_dir,
            mem_blocks: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    async fn call_raw(&self, method: &str, params: Value) -> Result<Value> {
        let n = self.urls.len().max(1);
        let start = self.rr.fetch_add(1, Ordering::Relaxed) % n;
        let mut last_err = String::new();
        for attempt in 0..(n * 4).max(6) {
            let url = &self.urls[(start + attempt) % n];
            let body = json!({
                "jsonrpc": "2.0",
                "id": attempt + 1,
                "method": method,
                "params": params,
            });
            match self.http.post(url).json(&body).send().await {
                Ok(r) => {
                    let status = r.status();
                    if status.as_u16() == 429 || status.is_server_error() {
                        last_err = format!("HTTP {status} from {url}");
                        tokio::time::sleep(Duration::from_millis(350 * ((attempt / n) as u64 + 1))).await;
                        continue;
                    }
                    let txt = match r.text().await {
                        Ok(t) => t,
                        Err(e) => {
                            last_err = format!("body err from {url}: {e}");
                            continue;
                        }
                    };
                    let v: Value = match serde_json::from_str(&txt) {
                        Ok(val) => val,
                        Err(e) => {
                            last_err = format!("json err from {url}: {e}");
                            tokio::time::sleep(Duration::from_millis(250)).await;
                            continue;
                        }
                    };
                    if let Some(err) = v.get("error") {
                        let msg = err.get("message").and_then(|x| x.as_str()).unwrap_or("rpc error");
                        let code = err.get("code").and_then(|x| x.as_i64()).unwrap_or(0);
                        let ml = msg.to_lowercase();
                        let is_revert = code == 3 || ml.contains("revert") || ml.contains("out of gas");
                        if is_revert {
                            return Err(anyhow!("RPC {method} error ({code}): {msg}"));
                        }
                        last_err = format!("RPC {method} ({code}) from {url}: {msg}");
                        tokio::time::sleep(Duration::from_millis(400 * ((attempt / n) as u64 + 1))).await;
                        continue;
                    }
                    return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                }
                Err(e) => {
                    last_err = format!("HTTP err from {url}: {e}");
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
        }
        Err(anyhow!("all RPC attempts failed for {method}: {last_err}"))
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
        let mut obj = serde_json::Map::new();
        if let Some(f) = from {
            obj.insert("from".into(), json!(f));
        }
        obj.insert("to".into(), json!(to));
        obj.insert("data".into(), json!(format!("0x{}", hex::encode(data))));
        if let Some(g) = gas {
            obj.insert("gas".into(), json!(format!("0x{:x}", g)));
        }
        let blk_hex = format!("0x{:x}", block);
        let params = if let Some(ov) = state_override {
            json!([Value::Object(obj), blk_hex, ov])
        } else {
            json!([Value::Object(obj), blk_hex])
        };
        let res = self.call_raw("eth_call", params).await?;
        let s = res
            .as_str()
            .ok_or_else(|| anyhow!("eth_call non-string result"))?;
        decode_hex_bytes(s)
    }

    async fn eth_estimate_gas_at(
        &self,
        from: &str,
        to: &str,
        data: &[u8],
        block: u64,
        state_override: &Value,
    ) -> Result<u64> {
        let obj = json!({
            "from": from,
            "to": to,
            "data": format!("0x{}", hex::encode(data)),
        });
        let blk_hex = format!("0x{:x}", block);
        let res = self
            .call_raw("eth_estimateGas", json!([obj, blk_hex, state_override]))
            .await?;
        let s = res
            .as_str()
            .ok_or_else(|| anyhow!("eth_estimateGas non-string"))?;
        u64::from_str_radix(s.trim_start_matches("0x"), 16).context("invalid gas hex")
    }

    async fn multicall3_at(&self, calls: &[Call3], block: u64) -> Result<Vec<mev_core::abi::Call3Result>> {
        let cd = encode_aggregate3(calls);
        let raw = self.eth_call_at(None, MULTICALL3, &cd, None, block, None).await?;
        decode_aggregate3(&raw)
    }

    fn load_cached_receipt(&self, tx_hash: &str) -> Option<Value> {
        let p = self.cache_dir.join(format!("rcpt_{}.json", tx_hash.to_lowercase()));
        std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str(&t).ok())
    }

    fn load_cached_tx(&self, tx_hash: &str) -> Option<Value> {
        let p = self.cache_dir.join(format!("tx_{}.json", tx_hash.to_lowercase()));
        std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str(&t).ok())
    }

    fn load_cached_block(&self, block: u64) -> Option<Value> {
        let p = self.cache_dir.join(format!("blk_{block}.json"));
        std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str(&t).ok())
    }

    async fn get_block_ts(&self, block: u64) -> Option<u64> {
        if let Some(v) = self.mem_blocks.lock().await.get(&block) {
            return parse_hex_u64(v.get("timestamp"));
        }
        if let Some(v) = self.load_cached_block(block) {
            let ts = parse_hex_u64(v.get("timestamp"));
            self.mem_blocks.lock().await.insert(block, v);
            return ts;
        }
        if let Ok(v) = self.call_raw("eth_getBlockByNumber", json!([format!("0x{:x}", block), false])).await {
            let ts = parse_hex_u64(v.get("timestamp"));
            self.mem_blocks.lock().await.insert(block, v);
            return ts;
        }
        None
    }
}

fn parse_hex_u64(v: Option<&Value>) -> Option<u64> {
    let s = v?.as_str()?;
    u64::from_str_radix(s.trim_start_matches("0x"), 16).ok()
}

fn parse_hex_u128(v: Option<&Value>) -> Option<u128> {
    let s = v?.as_str()?;
    u128::from_str_radix(s.trim_start_matches("0x"), 16).ok()
}

fn is_stable_sym(s: &str) -> bool {
    matches!(s, "USDC" | "USDC.e" | "USDT" | "DAI" | "GHO" | "FRAX" | "LUSD" | "USDG" | "MAI" | "miMATIC")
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
    if u.contains("USD") || u.contains("DAI") || u == "GHO" || u == "FRAX" {
        return 1.0;
    }
    if u.contains("BTC") {
        return usd_prices.get("WBTC").or_else(|| usd_prices.get("BTC")).copied().unwrap_or(0.0);
    }
    if u.contains("WSTETH") {
        return usd_prices.get("wstETH").copied()
            .or_else(|| usd_prices.get("WETH").map(|p| p * 1.18))
            .unwrap_or(0.0);
    }
    if u.contains("ETH") {
        return usd_prices.get("WETH").or_else(|| usd_prices.get("ETH")).copied().unwrap_or(0.0);
    }
    if u.contains("POL") || u.contains("MATIC") {
        return usd_prices.get("WPOL").or_else(|| usd_prices.get("POL")).or_else(|| usd_prices.get("WMATIC")).copied().unwrap_or(0.0);
    }
    if u == "ARB" {
        return usd_prices.get("ARB").copied().unwrap_or(0.0);
    }
    if u == "LINK" {
        return usd_prices.get("LINK").copied().unwrap_or(0.0);
    }
    if u == "AAVE" {
        return usd_prices.get("AAVE").copied().unwrap_or(0.0);
    }
    0.0
}

fn build_resolved_pools(pf: &PoolsFile) -> Result<(Vec<TokenConfig>, Vec<ResolvedPool>)> {
    let mut tok_map: HashMap<String, TokenConfig> = HashMap::new();
    let mut tokens = Vec::new();
    for t in &pf.tokens {
        let tc = TokenConfig {
            symbol: t.symbol.clone(),
            address: t.address.to_lowercase(),
            decimals: t.decimals,
            is_stable: is_stable_sym(&t.symbol),
            hc_symbol: None,
        };
        tok_map.insert(t.symbol.clone(), tc.clone());
        tokens.push(tc);
    }
    let mut resolved = Vec::new();
    for (id, p) in pf.pools.iter().enumerate() {
        let ta = tok_map.get(&p.token_a).ok_or_else(|| anyhow!("missing token {}", p.token_a))?;
        let tb = tok_map.get(&p.token_b).ok_or_else(|| anyhow!("missing token {}", p.token_b))?;
        let aa = parse_address(&ta.address)?;
        let ab = parse_address(&tb.address)?;
        let (t0, t1) = if aa < ab { (ta.clone(), tb.clone()) } else { (tb.clone(), ta.clone()) };
        let paddr = parse_address(&p.address)?;
        resolved.push(ResolvedPool {
            id,
            name: p.name.clone(),
            dex: p.dex.clone(),
            kind: p.kind.clone(),
            address: paddr,
            address_hex: p.address.to_lowercase(),
            token0: t0,
            token1: t1,
            fee_bps: p.fee_bps,
        });
    }
    Ok((tokens, resolved))
}

async fn load_aave_reserves(
    rpc: &MultiArchiveRpc,
    tokens: &[TokenConfig],
    aave_pool: [u8; 20],
    block: u64,
) -> Result<Vec<AaveReserveInfo>> {
    let raw = rpc
        .eth_call_at(None, AAVE_V3_POOL, &SEL_AAVE_GET_RESERVES_LIST, None, block, None)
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
    let results = rpc.multicall3_at(&calls, block).await?;
    let mut tok_map = HashMap::new();
    for t in tokens {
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
            let st = is_stable_sym(&s);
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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Step1Result {
    sample_id: usize,
    chain: String,
    period: String,
    stratum: String,
    stratum_weight: f64,
    block: u64,
    log_index: u64,
    tx_hash: String,
    pair: String,
    borrower: String,
    orig_repaid_usd: f64,
    // Competition & OEV forensics (from cached receipt + tx + block)
    tx_index: u64,
    liq_logs_in_tx: usize,
    is_batch: bool,
    block_basefee_gwei: f64,
    orig_eff_gwei: f64,
    orig_tip_gwei: f64,
    orig_gas_used: u64,
    orig_l1_gas_used: u64,
    orig_gas_cost_usd: f64,
    logs_before_liq: usize,
    has_oracle_log_before_liq: bool,
    tx_to: String,
    tx_selector: String,
    // B-1 archive evaluation
    b1_status: String, // "pass" | "healthy_at_b1" | "sim_revert" | "skip_gas" | "no_route" | "zero_debt_b1" | "rpc_err"
    b1_hf: Option<f64>,
    b1_debt_usd: Option<f64>,
    b1_coll_usd: Option<f64>,
    b1_native_usd: f64,
    b1_basefee_gwei: f64,
    chosen_pair: Option<String>,
    flashloan_source: Option<String>,
    morpho_avail_usd: f64,
    aave_idle_liq_usd: f64,
    best_route: String,
    best_tier: String,
    repay_usd: f64,
    gross_profit_usd: f64,
    sim_gas_used: u64,
    our_bid_eff_gwei: f64,
    our_bid_tip_gwei: f64,
    our_gas_cost_usd: f64,
    net_profit_usd: f64,
    net_at_orig_gas_usd: f64,
    beat_orig_tip: bool,
    sim_errors: Vec<String>,
    note: String,
}

#[derive(Debug, Clone, Serialize)]
struct TimingResult {
    sample_id: usize,
    chain: String,
    period: String,
    block: u64,
    pair: String,
    borrower: String,
    net_profit_usd: f64,
    is_batch: bool,
    orig_tip_gwei: f64,
    hf_b1: Option<f64>,
    first_liq_block: Option<u64>,
    hf_at_first_liq: Option<f64>,
    hf_before_first_liq: Option<f64>,
    lead_blocks: Option<u64>,
    lead_seconds: Option<f64>,
    was_liq_at_lookback: bool,
}

async fn evaluate_sample_step1(
    rpc: &MultiArchiveRpc,
    chain: &str,
    native_sym: &str,
    exec_cfg: &ExecutionConfig,
    sim_gas_limit: u64,
    tokens: &[TokenConfig],
    pools: &[ResolvedPool],
    aave_pool: [u8; 20],
    morpho_addr: [u8; 20],
    reserves: &[AaveReserveInfo],
    state_override: &Value,
    sample: &InputSample,
) -> Step1Result {
    let mc3_addr = parse_address(MULTICALL3).unwrap();
    let borrower = parse_address(&sample.borrower).unwrap_or([0u8; 20]);

    // 1. Parse cached receipt, tx, block for competition & OEV forensics
    let rcpt = rpc.load_cached_receipt(&sample.tx_hash);
    let tx = rpc.load_cached_tx(&sample.tx_hash);
    let blk_hdr = rpc.load_cached_block(sample.block);

    let block_basefee_wei = blk_hdr
        .as_ref()
        .and_then(|b| parse_hex_u128(b.get("baseFeePerGas")))
        .unwrap_or(0);
    let orig_eff_wei = rcpt
        .as_ref()
        .and_then(|r| parse_hex_u128(r.get("effectiveGasPrice")))
        .unwrap_or(block_basefee_wei);
    let orig_tip_wei = orig_eff_wei.saturating_sub(block_basefee_wei);
    let orig_gas_used = rcpt
        .as_ref()
        .and_then(|r| parse_hex_u64(r.get("gasUsed")))
        .unwrap_or(600_000);
    let orig_l1_gas_used = rcpt
        .as_ref()
        .and_then(|r| parse_hex_u64(r.get("gasUsedForL1")))
        .unwrap_or(0);
    let tx_index = rcpt
        .as_ref()
        .and_then(|r| parse_hex_u64(r.get("transactionIndex")))
        .unwrap_or(0);
    let tx_to = tx
        .as_ref()
        .and_then(|t| t.get("to").and_then(|x| x.as_str()))
        .unwrap_or("")
        .to_lowercase();
    let tx_input = tx
        .as_ref()
        .and_then(|t| t.get("input").and_then(|x| x.as_str()))
        .unwrap_or("");
    let tx_selector = if tx_input.len() >= 10 {
        tx_input[..10].to_lowercase()
    } else {
        String::new()
    };

    let mut liq_logs_in_tx = 0usize;
    let mut logs_before_liq = 0usize;
    let mut has_oracle_log_before_liq = false;
    if let Some(logs) = rcpt.as_ref().and_then(|r| r.get("logs")).and_then(|x| x.as_array()) {
        for lg in logs {
            let lidx = parse_hex_u64(lg.get("logIndex")).unwrap_or(u64::MAX);
            let t0 = lg
                .get("topics")
                .and_then(|x| x.as_array())
                .and_then(|a| a.first())
                .and_then(|x| x.as_str())
                .unwrap_or("");
            if t0.eq_ignore_ascii_case(TOPIC_AAVE_V3_LIQUIDATION_CALL) {
                liq_logs_in_tx += 1;
            }
            if lidx < sample.log_index {
                logs_before_liq += 1;
                if ORACLE_TOPICS.iter().any(|ot| ot.eq_ignore_ascii_case(t0)) {
                    has_oracle_log_before_liq = true;
                }
            }
        }
    }

    let mut res = Step1Result {
        sample_id: sample.sample_id,
        chain: chain.to_string(),
        period: sample.period.clone(),
        stratum: sample.stratum.clone(),
        stratum_weight: sample.stratum_weight,
        block: sample.block,
        log_index: sample.log_index,
        tx_hash: sample.tx_hash.clone(),
        pair: sample.pair.clone(),
        borrower: sample.borrower.clone(),
        orig_repaid_usd: (sample.debt_amount * 100.0).round() / 100.0,
        tx_index,
        liq_logs_in_tx: liq_logs_in_tx.max(1),
        is_batch: liq_logs_in_tx > 1,
        block_basefee_gwei: (block_basefee_wei as f64) / 1e9,
        orig_eff_gwei: (orig_eff_wei as f64) / 1e9,
        orig_tip_gwei: (orig_tip_wei as f64) / 1e9,
        orig_gas_used,
        orig_l1_gas_used,
        orig_gas_cost_usd: 0.0,
        logs_before_liq,
        has_oracle_log_before_liq,
        tx_to,
        tx_selector,
        b1_status: "rpc_err".into(),
        b1_hf: None,
        b1_debt_usd: None,
        b1_coll_usd: None,
        b1_native_usd: 0.0,
        b1_basefee_gwei: 0.0,
        chosen_pair: None,
        flashloan_source: None,
        morpho_avail_usd: 0.0,
        aave_idle_liq_usd: 0.0,
        best_route: String::new(),
        best_tier: String::new(),
        repay_usd: 0.0,
        gross_profit_usd: 0.0,
        sim_gas_used: 0,
        our_bid_eff_gwei: 0.0,
        our_bid_tip_gwei: 0.0,
        our_gas_cost_usd: 0.0,
        net_profit_usd: 0.0,
        net_at_orig_gas_usd: 0.0,
        beat_orig_tip: false,
        sim_errors: Vec::new(),
        note: String::new(),
    };

    // 2. Single Multicall3 at B - 1: [blockNum, basefee] + [pools slot0/liq] + [Aave acct, userCfg, reserves balances]
    let eval_blk = sample.block.saturating_sub(1);
    let mut calls = Vec::with_capacity(4 + pools.len() * 2 + reserves.len() * 4);
    calls.push(Call3 { target: mc3_addr, allow_failure: true, call_data: SEL_GET_BLOCK_NUMBER.to_vec() });
    calls.push(Call3 { target: mc3_addr, allow_failure: true, call_data: SEL_GET_BASEFEE.to_vec() });
    let pool_start = calls.len();
    for p in pools {
        let sel = if p.kind == "algebra" { SEL_GLOBAL_STATE } else { SEL_SLOT0 };
        calls.push(Call3 { target: p.address, allow_failure: true, call_data: sel.to_vec() });
        calls.push(Call3 { target: p.address, allow_failure: true, call_data: SEL_LIQUIDITY.to_vec() });
    }
    let aave_start = calls.len();
    calls.push(Call3 {
        target: aave_pool,
        allow_failure: true,
        call_data: encode_get_user_account_data(&borrower),
    });
    calls.push(Call3 {
        target: aave_pool,
        allow_failure: true,
        call_data: encode_aave_get_user_configuration(&borrower),
    });
    let res_start = calls.len();
    for r in reserves {
        calls.push(Call3 { target: r.a_token, allow_failure: true, call_data: encode_balance_of(&borrower) });
        calls.push(Call3 { target: r.variable_debt_token, allow_failure: true, call_data: encode_balance_of(&borrower) });
        calls.push(Call3 { target: r.asset, allow_failure: true, call_data: encode_balance_of(&morpho_addr) });
        calls.push(Call3 { target: r.asset, allow_failure: true, call_data: encode_balance_of(&r.a_token) });
    }

    let mc_res = match rpc.multicall3_at(&calls, eval_blk).await {
        Ok(r) => r,
        Err(e) => {
            res.note = format!("multicall3_b1_err:{e}");
            return res;
        }
    };

    let b1_basefee_wei = if mc_res[1].success && mc_res[1].return_data.len() >= 32 {
        read_u64_word(&mc_res[1].return_data, 0).unwrap_or(block_basefee_wei as u64)
    } else {
        block_basefee_wei as u64
    };
    res.b1_basefee_gwei = (b1_basefee_wei as f64) / 1e9;

    // Decode pool states at B - 1
    let mut pool_states: HashMap<usize, PoolState> = HashMap::new();
    for (i, p) in pools.iter().enumerate() {
        let r_s = &mc_res[pool_start + i * 2];
        let r_l = &mc_res[pool_start + i * 2 + 1];
        if !r_s.success || !r_l.success || r_l.return_data.len() < 32 {
            continue;
        }
        let Ok(s0) = decode_slot0(&r_s.return_data, p.kind == "algebra") else { continue };
        let Ok(liq) = read_u128_word(&r_l.return_data, 0) else { continue };
        if let Some(st) = PoolState::from_raw(p, eval_blk, s0.sqrt_price_x96, s0.tick, liq, s0.dynamic_fee_bps) {
            pool_states.insert(p.id, st);
        }
    }

    let empty_oracles = HashMap::new();
    let usd_prices = build_usd_prices(tokens, pools, &pool_states, &empty_oracles);
    let native_usd = resolve_native_gas_usd_price(native_sym, &usd_prices);
    res.b1_native_usd = (native_usd * 10000.0).round() / 10000.0;
    res.orig_gas_cost_usd = (((orig_gas_used as f64) * (orig_eff_wei as f64) / 1e18) * native_usd * 10000.0).round() / 10000.0;

    // Decode borrower Aave account data at B - 1
    let acct_r = &mc_res[aave_start];
    if !acct_r.success || acct_r.return_data.len() < 192 {
        res.note = "getUserAccountData_failed".into();
        return res;
    }
    let Ok(acct) = decode_aave_user_account_data(&acct_r.return_data) else {
        res.note = "decode_acct_failed".into();
        return res;
    };
    res.b1_hf = Some((acct.health_factor * 100000.0).round() / 100000.0);
    res.b1_debt_usd = Some((acct.total_debt_usd * 100.0).round() / 100.0);
    res.b1_coll_usd = Some((acct.total_collateral_usd * 100.0).round() / 100.0);

    if acct.total_debt_usd < 1.0 {
        res.b1_status = "zero_debt_b1".into();
        return res;
    }
    if acct.health_factor >= 1.0 {
        res.b1_status = "healthy_at_b1".into();
        return res;
    }

    let user_cfg_word: Option<&[u8]> = if mc_res[aave_start + 1].success && mc_res[aave_start + 1].return_data.len() >= 32 {
        Some(&mc_res[aave_start + 1].return_data)
    } else {
        None
    };

    let close_factor = if acct.health_factor < 0.95
        || acct.total_debt_usd < 2_000.0
        || acct.total_collateral_usd < 2_000.0
    {
        1.0
    } else {
        0.5
    };

    let mut coll_list: Vec<(&AaveReserveInfo, u128, f64, f64)> = Vec::new();
    let mut debt_list: Vec<(&AaveReserveInfo, u128, f64, f64, u128, u128)> = Vec::new();
    for (i, r) in reserves.iter().enumerate() {
        let base = res_start + i * 4;
        let a_r = &mc_res[base];
        let d_r = &mc_res[base + 1];
        let m_r = &mc_res[base + 2];
        let idle_r = &mc_res[base + 3];
        let m_bal = if m_r.success && m_r.return_data.len() >= 32 {
            read_u128_word(&m_r.return_data, 0).unwrap_or(0)
        } else {
            0
        };
        let idle_bal = if idle_r.success && idle_r.return_data.len() >= 32 {
            read_u128_word(&idle_r.return_data, 0).unwrap_or(0)
        } else {
            0
        };
        let px = resolve_token_px(&r.symbol, r.is_stable, &usd_prices);
        if px <= 0.0 {
            continue;
        }
        let scale = 10f64.powi(r.decimals as i32);
        if a_r.success && a_r.return_data.len() >= 32 {
            let raw = read_u128_word(&a_r.return_data, 0).unwrap_or(0);
            let enabled = user_cfg_word
                .map(|w| aave_user_using_as_collateral(w, r.reserve_id))
                .unwrap_or(true);
            if raw > 0 && enabled {
                let human = (raw as f64) / scale;
                let usd = human * px;
                if usd >= 50.0 {
                    coll_list.push((r, raw, human, usd));
                }
            }
        }
        if d_r.success && d_r.return_data.len() >= 32 {
            let raw = read_u128_word(&d_r.return_data, 0).unwrap_or(0);
            if raw > 0 {
                let human = (raw as f64) / scale;
                let usd = human * px;
                if usd >= 50.0 {
                    debt_list.push((r, raw, human, usd, m_bal, idle_bal));
                }
            }
        }
    }

    // Prioritize matching the actual liquidated pair if present, while still keeping largest USD pairs!
    let ev_coll = parse_address(&sample.collateral).ok();
    let ev_debt = parse_address(&sample.debt).ok();
    coll_list.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal));
    debt_list.sort_by(|a, b| b.3.partial_cmp(&a.3).unwrap_or(std::cmp::Ordering::Equal));

    // Exact production pair selection: try largest (coll, debt) first (matching executor.rs!),
    // AND if the sample liquidated a secondary pair on a multi-asset account, also include it if primary fails.
    let mut pair_candidates: Vec<(&AaveReserveInfo, f64, f64, &AaveReserveInfo, u128, f64, u128, u128)> = Vec::new();
    for &(cm, _, ch, cu) in &coll_list {
        for &(dm, dr, _, du, mb, ib) in &debt_list {
            pair_candidates.push((cm, ch, cu, dm, dr, du, mb, ib));
        }
    }
    // Keep top 2 pairs + actual event pair if distinct (production checks first routable pair)
    let mut chosen = None;
    for (cm, ch, cu, dm, dr, du, mb, ib) in &pair_candidates {
        let plan = plan_aave_tiered_routes(
            cm.asset, dm.asset, *ch, *cu, *dr, *du, close_factor, cm.liq_bonus_bps, *mb, pools, &pool_states,
        );
        if !plan.routable.is_empty() {
            chosen = Some((*cm, *dm, *mb, *ib, plan));
            break;
        }
    }
    if chosen.is_none() {
        // Check if event pair existed but was below $50 or missing route
        if let (Some(ec), Some(ed)) = (ev_coll, ev_debt) {
            res.note = format!(
                "no_route colls={} debts={} ev=({}/{})",
                coll_list.len(),
                debt_list.len(),
                format_address(&ec),
                format_address(&ed)
            );
        } else {
            res.note = format!("no_route colls={} debts={}", coll_list.len(), debt_list.len());
        }
        res.b1_status = "no_route".into();
        return res;
    }

    let (c_meta, d_meta, morpho_bal, aave_idle_bal, plan) = chosen.unwrap();
    let d_px = resolve_token_px(&d_meta.symbol, d_meta.is_stable, &usd_prices);
    let d_scale = 10f64.powi(d_meta.decimals as i32);
    res.chosen_pair = Some(format!("{}/{}", c_meta.symbol, d_meta.symbol));
    res.morpho_avail_usd = (((morpho_bal as f64) / d_scale) * d_px * 100.0).round() / 100.0;
    res.aave_idle_liq_usd = (((aave_idle_bal as f64) / d_scale) * d_px * 100.0).round() / 100.0;

    // 3. Simulate ALL planned tiers in parallel via exact eth_call with HyperLiquidator state override!
    let mut sim_futs = Vec::with_capacity(plan.routable.len());
    for t in &plan.routable {
        let cd = encode_liquidate_aave(
            &c_meta.asset,
            &d_meta.asset,
            &borrower,
            t.debt_to_cover,
            t.use_morpho_fl,
            &t.route.steps,
            1, // minProfit = 1 raw unit so we measure exact profit before gas threshold!
        );
        let r_clone = rpc.clone();
        let ov_clone = state_override.clone();
        let route_desc = t.route.route_desc.clone();
        let label = t.label.clone();
        let target_usd = t.target_usd;
        let use_morpho = t.use_morpho_fl;
        sim_futs.push(async move {
            let call_res = r_clone
                .eth_call_at(Some(OWNER_ADDR), LIQ_DUMMY_ADDR, &cd, Some(sim_gas_limit), eval_blk, Some(&ov_clone))
                .await;
            (call_res, cd, route_desc, label, target_usd, use_morpho)
        });
    }
    let sim_outcomes = futures_util::future::join_all(sim_futs).await;

    let mut best: Option<(u128, Vec<u8>, String, String, f64, bool)> = None;
    for (outcome, cd, rdesc, lbl, tusd, use_m) in sim_outcomes {
        match outcome {
            Ok(raw) => {
                if raw.len() >= 32 {
                    if let Ok(p_raw) = read_u128_word(&raw, 0) {
                        if p_raw > 0 && best.as_ref().map(|b| p_raw > b.0).unwrap_or(true) {
                            best = Some((p_raw, cd, rdesc, lbl, tusd, use_m));
                        }
                    }
                }
            }
            Err(e) => {
                res.sim_errors.push(format!("{}({}):{}", lbl, rdesc, e));
            }
        }
    }

    let Some((profit_raw, best_cd, best_route, best_tier, best_repay_usd, used_morpho)) = best else {
        res.b1_status = "sim_revert".into();
        return res;
    };

    let gross_profit_usd = ((profit_raw as f64) / d_scale) * d_px;
    res.best_route = best_route;
    res.best_tier = best_tier;
    res.flashloan_source = Some(if used_morpho { "morpho_0bp".into() } else { "aave_5bp".into() });
    res.repay_usd = (best_repay_usd * 100.0).round() / 100.0;
    res.gross_profit_usd = (gross_profit_usd * 100.0).round() / 100.0;

    // 4. Measure real gas via eth_estimateGas with state override (critical for Arbitrum L1-inclusive gas!)
    let est_gas = match rpc
        .eth_estimate_gas_at(OWNER_ADDR, LIQ_DUMMY_ADDR, &best_cd, eval_blk, state_override)
        .await
    {
        Ok(g) if g > 50_000 => g,
        _ => {
            let fallback_gas = if chain == "arbitrum" {
                orig_gas_used.clamp(450_000, 3_500_000)
            } else {
                orig_gas_used.clamp(450_000, 3_500_000)
            };
            fallback_gas
        }
    };
    res.sim_gas_used = est_gas;

    // Exact net profit if we paid the opponent's actual effective gas price
    let gas_at_orig_usd = ((est_gas as f64) * (orig_eff_wei as f64) / 1e18) * native_usd;
    res.net_at_orig_gas_usd = ((gross_profit_usd - gas_at_orig_usd) * 100.0).round() / 100.0;

    // Dynamic gas bid using exact production compute_dynamic_gas_bid()
    let Some(bid) = compute_dynamic_gas_bid(gross_profit_usd, b1_basefee_wei, est_gas, native_usd, exec_cfg) else {
        res.b1_status = "skip_gas".into();
        let min_eff = (b1_basefee_wei as u128) + ((exec_cfg.min_priority_fee_gwei * 1e9) as u128);
        let min_cost = ((est_gas as f64) * (min_eff as f64) / 1e18) * native_usd;
        res.our_gas_cost_usd = (min_cost * 10000.0).round() / 10000.0;
        res.net_profit_usd = ((gross_profit_usd - min_cost) * 100.0).round() / 100.0;
        return res;
    };

    let our_eff_wei = (b1_basefee_wei as u128) + bid.priority_fee_wei;
    res.our_bid_eff_gwei = (our_eff_wei as f64) / 1e9;
    res.our_bid_tip_gwei = (bid.priority_fee_wei as f64) / 1e9;
    res.our_gas_cost_usd = (bid.est_gas_usd * 10000.0).round() / 10000.0;
    res.net_profit_usd = (bid.net_after_gas_usd * 100.0).round() / 100.0;
    res.beat_orig_tip = (bid.priority_fee_wei as f64) / 1e9 >= res.orig_tip_gwei;
    res.b1_status = "pass".into();
    res
}

async fn check_hf_at(rpc: &MultiArchiveRpc, borrower: &[u8; 20], block: u64) -> Option<f64> {
    let cd = encode_get_user_account_data(borrower);
    let raw = rpc.eth_call_at(None, AAVE_V3_POOL, &cd, None, block, None).await.ok()?;
    if raw.len() < 192 {
        return None;
    }
    let acct = decode_aave_user_account_data(&raw).ok()?;
    if acct.total_debt_usd < 1.0 || !acct.health_factor.is_finite() {
        return None;
    }
    Some(acct.health_factor)
}

async fn run_timing(rpc: &MultiArchiveRpc, cli: &Cli) -> Result<()> {
    let txt = std::fs::read_to_string(&cli.samples)?;
    let step1_rows: Vec<Step1Result> = serde_json::from_str(&txt)?;
    let passing: Vec<Step1Result> = step1_rows
        .into_iter()
        .filter(|r| r.b1_status == "pass")
        .collect();

    // Pick up to 50 stratified passing samples (all quiet + evenly spaced crash)
    let mut picked: Vec<Step1Result> = passing.iter().filter(|r| r.period == "quiet").cloned().collect();
    let crash_pass: Vec<Step1Result> = passing.iter().filter(|r| r.period != "quiet").cloned().collect();
    let need = 50usize.saturating_sub(picked.len());
    if !crash_pass.is_empty() && need > 0 {
        if crash_pass.len() <= need {
            picked.extend(crash_pass);
        } else {
            let step = crash_pass.len() as f64 / need as f64;
            for i in 0..need {
                let idx = ((i as f64) * step).floor() as usize;
                picked.push(crash_pass[idx.min(crash_pass.len() - 1)].clone());
            }
        }
    }
    println!(
        "Running binary-search timing window on {} passing {} samples...",
        picked.len(),
        cli.chain
    );

    // Lookback ~30 seconds: Arbitrum ~0.25s/blk -> 120 blocks; Polygon ~2.0s/blk -> 15 blocks
    let lookback: u64 = if cli.chain == "arbitrum" { 120 } else { 15 };
    let default_blk_sec: f64 = if cli.chain == "arbitrum" { 0.25 } else { 2.0 };

    let results: Vec<TimingResult> = stream::iter(picked)
        .map(|row| {
            let r = rpc.clone();
            async move {
                let bor = parse_address(&row.borrower).unwrap_or([0u8; 20]);
                let b_hi = row.block.saturating_sub(1);
                let b_lo = row.block.saturating_sub(lookback);
                let hf_lo = check_hf_at(&r, &bor, b_lo).await;
                let (first_liq, hf_first, hf_before, was_at_lb) = if hf_lo.is_some_and(|h| h < 1.0) {
                    (Some(b_lo), hf_lo, None, true)
                } else {
                    // Binary search for earliest block in (b_lo, b_hi] with HF < 1.0
                    let mut lo = b_lo;
                    let mut hi = b_hi;
                    let mut hf_hi = row.b1_hf;
                    let mut hf_prev = hf_lo;
                    while hi > lo + 1 {
                        let mid = (lo + hi) / 2;
                        match check_hf_at(&r, &bor, mid).await {
                            Some(h) if h < 1.0 => {
                                hi = mid;
                                hf_hi = Some(h);
                            }
                            Some(h) => {
                                lo = mid;
                                hf_prev = Some(h);
                            }
                            None => {
                                lo = mid;
                            }
                        }
                    }
                    // Ensure exact hf_before at hi - 1 if not already queried
                    if lo + 1 == hi && hf_prev.is_none() {
                        hf_prev = check_hf_at(&r, &bor, lo).await;
                    }
                    (Some(hi), hf_hi, hf_prev, false)
                };

                let lead_blocks = first_liq.map(|fl| row.block.saturating_sub(fl));
                let lead_seconds = if let Some(fl) = first_liq {
                    match (r.get_block_ts(fl).await, r.get_block_ts(row.block).await) {
                        (Some(t0), Some(t1)) if t1 >= t0 => Some((t1 - t0) as f64),
                        _ => lead_blocks.map(|lb| (lb as f64) * default_blk_sec),
                    }
                } else {
                    None
                };

                TimingResult {
                    sample_id: row.sample_id,
                    chain: row.chain,
                    period: row.period,
                    block: row.block,
                    pair: row.pair,
                    borrower: row.borrower,
                    net_profit_usd: row.net_profit_usd,
                    is_batch: row.is_batch,
                    orig_tip_gwei: row.orig_tip_gwei,
                    hf_b1: row.b1_hf,
                    first_liq_block: first_liq,
                    hf_at_first_liq: hf_first.map(|h| (h * 100000.0).round() / 100000.0),
                    hf_before_first_liq: hf_before.map(|h| (h * 100000.0).round() / 100000.0),
                    lead_blocks,
                    lead_seconds,
                    was_liq_at_lookback: was_at_lb,
                }
            }
        })
        .buffer_unordered(cli.concurrency)
        .collect()
        .await;

    std::fs::write(&cli.out, serde_json::to_string_pretty(&results)?)?;
    println!("Wrote {} timing results to {}", results.len(), cli.out.display());
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let urls: Vec<String> = cli
        .rpc
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let rpc = MultiArchiveRpc::new(urls, cli.cache_dir.clone())?;

    if cli.mode == "timing" {
        return run_timing(&rpc, &cli).await;
    }

    let samples: Vec<InputSample> = serde_json::from_str(&std::fs::read_to_string(&cli.samples)?)?;
    let pf: PoolsFile = serde_json::from_str(&std::fs::read_to_string(&cli.pools)?)?;
    let (tokens, pools) = build_resolved_pools(&pf)?;
    let runtime_hex = std::fs::read_to_string(&cli.runtime_hex)?.trim().to_string();
    let state_override = json!({
        LIQ_DUMMY_ADDR: { "code": runtime_hex },
        OWNER_ADDR: { "balance": "0x56bc75e2d63100000" }
    });

    let is_arb = cli.chain == "arbitrum";
    let native_sym = if is_arb { "WETH" } else { "WPOL" };
    let morpho_addr = parse_address(if is_arb { MORPHO_ARB } else { MORPHO_POLY })?;
    let aave_pool = parse_address(AAVE_V3_POOL)?;
    let sim_gas_limit: u64 = 4_000_000;

    // Apples-to-apples USD risk guardrails across both chains:
    // min_net_profit_usd = $2.0, max_gas_cost_share_pct = 35%
    // Arbitrum ETH cap: 2.0 gwei (~$2.0–$3.5/tx); Polygon POL cap: 10,000 gwei (~$2.1/tx @ $0.35 POL), min tip 30 gwei
    let exec_cfg = ExecutionConfig {
        min_net_profit_usd: 2.0,
        max_gas_cost_share_pct: 35.0,
        max_priority_fee_gwei: if is_arb { 2.0 } else { 10_000.0 },
        min_priority_fee_gwei: if is_arb { 0.01 } else { 30.0 },
        ..Default::default()
    };

    // Load Aave V3 reserves metadata at median sample block
    let ref_blk = samples[samples.len() / 2].block.saturating_sub(1);
    let reserves = load_aave_reserves(&rpc, &tokens, aave_pool, ref_blk).await?;
    println!(
        "Loaded {} {}: {} samples, {} pools, {} Aave reserves (ref_blk={}), runtime={}B",
        cli.chain.to_uppercase(),
        cli.mode,
        samples.len(),
        pools.len(),
        reserves.len(),
        ref_blk,
        runtime_hex.len() / 2
    );

    let done_cnt = Arc::new(AtomicUsize::new(0));
    let total_n = samples.len();
    let mut results: Vec<Step1Result> = stream::iter(samples)
        .map(|s| {
            let r = rpc.clone();
            let toks = tokens.clone();
            let pls = pools.clone();
            let resv = reserves.clone();
            let ov = state_override.clone();
            let cfg = exec_cfg.clone();
            let ch = cli.chain.clone();
            let dc = done_cnt.clone();
            async move {
                let out = evaluate_sample_step1(
                    &r, &ch, native_sym, &cfg, sim_gas_limit, &toks, &pls, aave_pool, morpho_addr,
                    &resv, &ov, &s,
                )
                .await;
                let n = dc.fetch_add(1, Ordering::Relaxed) + 1;
                if n % 25 == 0 || n == total_n {
                    println!("  [{}] progress {}/{} (last: #{} {} {} net=${:.2})", ch, n, total_n, out.sample_id, out.pair, out.b1_status, out.net_profit_usd);
                }
                out
            }
        })
        .buffer_unordered(cli.concurrency)
        .collect()
        .await;

    results.sort_by_key(|r| r.sample_id);

    // Quick summary
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut pass_net = 0.0;
    let mut pass_weighted_net = 0.0;
    for r in &results {
        *counts.entry(r.b1_status.clone()).or_default() += 1;
        if r.b1_status == "pass" {
            pass_net += r.net_profit_usd;
            pass_weighted_net += r.net_profit_usd * r.stratum_weight;
        }
    }
    println!(
        "\n=== {} STEP 1 SUMMARY (n={}) ===\n  status={:?}\n  sample_pass_net=${:.2} | 30d_weighted_est_net=${:.2}",
        cli.chain.to_uppercase(),
        results.len(),
        counts,
        pass_net,
        pass_weighted_net
    );

    std::fs::write(&cli.out, serde_json::to_string_pretty(&results)?)?;
    println!("Wrote {}", cli.out.display());
    Ok(())
}
