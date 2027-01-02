use anyhow::{Context, Result};
use mev_core::abi::{
    aave_user_is_borrowing, aave_user_using_as_collateral, call_l2_block_number,
    decode_aave_reserve_data, decode_aave_user_account_data, decode_address_array,
    decode_erc20_decimals, decode_erc20_symbol, decode_euler_account_liquidity,
    decode_morpho_market_params, decode_morpho_position, encode_aave_get_reserve_data,
    encode_aave_get_user_configuration, encode_aave_get_user_emode, encode_balance_of,
    encode_euler_account_liquidity, encode_get_user_account_data, encode_morpho_borrow_rate_view,
    encode_morpho_id_to_market_params, encode_morpho_position, format_address, parse_address,
    parse_bytes32, read_address_word, read_u128_word, read_u64_word, Call3,
    DecodedMorphoMarketParams, SEL_AAVE_GET_RESERVES_LIST, SEL_ERC20_DECIMALS, SEL_ERC20_SYMBOL,
    SEL_EULER_ASSET, SEL_GET_BASEFEE, TOPIC_AAVE_V3_BORROW, TOPIC_AAVE_V3_LIQUIDATION_CALL,
    TOPIC_AAVE_V3_REPAY, TOPIC_AAVE_V3_SUPPLY, TOPIC_AAVE_V3_WITHDRAW, TOPIC_EULER_V2_BORROW,
    TOPIC_EULER_V2_LIQUIDATE, TOPIC_EULER_V2_REPAY, TOPIC_MORPHO_BORROW, TOPIC_MORPHO_LIQUIDATE,
    TOPIC_MORPHO_REPAY,
};
use mev_core::config::{LendingConfig, LendingProtocolConfig, TokenConfig};
use mev_core::lending::{
    evaluate_aave_borrower, evaluate_morpho_borrower,
    morpho_lif_bonus_bps, LiquidationCandidate, LiquidationStatus,
};
use mev_core::morpho::{eta_to_liquidation_secs, market_calls, AccruedMarket};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use crate::reconcile::{checkpoint_path, validate_log, Coverage};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tracing::{info, warn};

use crate::rpc::EvmRpcClient;
use crate::telemetry::ShadowTelemetry;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct BorrowerStoreFile {
    protocols: BTreeMap<String, ProtocolCursor>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct ProtocolCursor {
    pub head_block: u64,
    pub backfill_block: u64,
    pub borrowers: BTreeSet<String>,
}

#[derive(Debug, Clone, Default)]
pub struct LendingStats {
    pub total_borrowers: usize,
    pub active_debt_borrowers: usize,
    pub watch_count: usize,
    pub ready_count: usize,
    pub lowest_hf: Option<f64>,
    pub lowest_hf_desc: Option<String>,
}

/// Fully-resolved actionable liquidation payload passed to `LiquidationExecutor` when
/// a borrower crosses below `execution.trigger_hf_threshold`.
#[derive(Debug, Clone)]
pub enum ActionableLiquidation {
    Morpho {
        protocol_label: String,
        morpho_addr: [u8; 20],
        market_id: [u8; 32],
        market_params: DecodedMorphoMarketParams,
        borrower: [u8; 20],
        borrower_hex: String,
        borrow_shares_raw: u128,
        collateral_raw: u128,
        borrowed_assets_human: f64,
        collateral_human: f64,
        loan_symbol: String,
        loan_decimals: u8,
        coll_symbol: String,
        coll_decimals: u8,
        loan_px_usd: f64,
        debt_usd: f64,
        health_factor: f64,
        est_net_profit_usd: f64,
    },
    Aave {
        protocol_name: String,
        pool_addr: [u8; 20],
        borrower: [u8; 20],
        borrower_hex: String,
        collateral_usd: f64,
        debt_usd: f64,
        health_factor: f64,
        close_factor: f64,
        est_net_profit_usd: f64,
    },
    Euler {
        protocol_name: String,
        vault_addr: [u8; 20],
        borrower: [u8; 20],
        borrower_hex: String,
        collateral_usd: f64,
        debt_usd: f64,
        health_factor: f64,
        est_net_profit_usd: f64,
    },
}

#[derive(Debug, Clone)]
struct MorphoMarketMeta {
    pub params: DecodedMorphoMarketParams,
    pub loan_symbol: String,
    pub loan_decimals: u8,
    pub loan_is_stable: bool,
    pub coll_symbol: String,
    pub coll_decimals: u8,
    pub lltv: f64,
}

#[derive(Debug, Clone)]
struct AaveSyncReserve {
    reserve_id: u16,
    a_token: [u8; 20],
    variable_debt_token: [u8; 20],
    symbol: String,
    decimals: u8,
    is_stable: bool,
    family: &'static str,
}

#[derive(Debug, Clone)]
struct HotAaveTarget {
    proto_name: String,
    flashloan_fee_bps: f64,
    pool_addr: [u8; 20],
    borrower_addr: [u8; 20],
    borrower_hex: String,
    last_hf: f64,
    is_correlated: bool,
}

#[derive(Debug, Clone)]
struct HotMorphoTarget {
    proto_name: String,
    flashloan_fee_bps: f64,
    morpho_addr: [u8; 20],
    market_id: [u8; 32],
    borrower_addr: [u8; 20],
    borrower_hex: String,
}

#[derive(Debug, Clone)]
struct HotEulerTarget {
    proto_name: String,
    flashloan_fee_bps: f64,
    vault_addr: [u8; 20],
    borrower_addr: [u8; 20],
    borrower_hex: String,
}

pub struct LendingTickOutcome {
    pub actionable: Vec<ActionableLiquidation>,
    pub hot_block_number: Option<u64>,
    pub hot_basefee_wei: Option<u64>,
    pub hot_rpc_ms: Option<f64>,
    pub trigger_source: String,
}

struct PollTarget {
    proto_name: String,
    proto_kind: String,
    flashloan_fee_bps: f64,
    pool_addr: [u8; 20],
    borrower_addr: [u8; 20],
    borrower_hex: String,
}

struct MorphoPollTarget {
    proto_name: String,
    flashloan_fee_bps: f64,
    morpho_addr: [u8; 20],
    market_id: [u8; 32],
    borrower_addr: [u8; 20],
    borrower_hex: String,
}

/// Incremental non-blocking cold-sweep state machine: processes at most 2 chunks (~200 borrowers,
/// ~60ms) per 250ms main-loop tick so HyperCore price-shock hot wakeups ALWAYS preempt cold sweeps!
struct ColdSweepState {
    block_number: u64,
    targets: Vec<PollTarget>,
    morpho_targets: Vec<MorphoPollTarget>,
    aave_cursor: usize,
    morpho_cursor: usize,
    failed_morpho_markets: HashSet<[u8; 32]>,
    active_debt_borrowers: usize,
    candidates: Vec<LiquidationCandidate>,
    new_hot_aave: Vec<HotAaveTarget>,
    new_hot_morpho: Vec<HotMorphoTarget>,
    new_hot_euler: Vec<HotEulerTarget>,
    morpho_raw_markets: HashMap<[u8; 32], [u8; 192]>,
    lowest_hf: Option<(f64, String)>,
    prune_entries: Vec<(String, String)>,
    ok_chunks: usize,
    failed_chunks: usize,
    chunk_retries: u8,
    last_chunk_at: Option<Instant>,
    backoff_until: Option<Instant>,
    started_at: Instant,
}

#[derive(Debug, Serialize)]
struct ExternalLiqRecord {
    ts_ms: i64,
    chain_id: u64,
    block: u64,
    tx_hash: String,
    log_index: u64,
    protocol: String,
    market_id: Option<String>,
    pair: String,
    borrower: String,
    caller: String,
    repaid_usd: f64,
    est_bonus_usd: f64,
    in_allowlist: bool,
    is_routable: bool,
    in_borrower_index: bool,
    in_hot_list: bool,
    recognized_before_opponent: bool,
    first_seen_block: Option<u64>,
    classification: String,
}

#[allow(clippy::too_many_arguments)]
fn classify_external_liquidation(
    is_ours: bool,
    in_allowlist: bool,
    is_routable: bool,
    repaid_usd: f64,
    min_debt_usd: f64,
    est_bonus_usd: f64,
    in_borrower_index: bool,
) -> &'static str {
    if is_ours {
        "ours_executed"
    } else if !in_allowlist {
        "not_in_allowlist"
    } else if !is_routable {
        "unroutable_market"
    } else if !repaid_usd.is_finite() || repaid_usd <= 0.0 {
        "unpriced"
    } else if est_bonus_usd < 2.0 {
        // Sub-$2 liquidation bonus (e.g. $0.0002-$30 dust sweeps) is strictly below our
        // min_net_profit_usd guardrail regardless of total remaining account debt.
        "below_min_profit"
    } else if repaid_usd < min_debt_usd {
        // A liquidator may repay only a fraction of the outstanding debt while still earning >=$2 bonus.
        "small_repayment"
    } else if !in_borrower_index {
        "not_indexed_borrower"
    } else {
        "missed_in_scope"
    }
}

// Fast 1s critical polling:
// - Correlated pairs (USDe/USDC, cbETH/WETH, wstETH/WETH) stay tight at 1.0..=1.00005 (0.5bp)
//   so stablecoin loops at HF=1.0049 do not waste 24/7 Alchemy RPC calls.
// - Volatile pairs (cbBTC/USDC, WETH/USDC, Aave V3) widen to 1.0..=1.006 (60bp), which captures
//   86% of fresh Chainlink crash crossings at $0 idle cost in quiet markets.
type MonitorKey = ([u8; 20], Option<[u8; 32]>, [u8; 20]);

fn asset_family(sym: &str) -> &'static str {
    let u = sym.to_ascii_uppercase();
    if u.contains("USD") || u.contains("DAI") {
        "USD"
    } else if u.contains("HYPE") {
        "HYPE"
    } else if u.contains("BTC") {
        "BTC"
    } else if u.contains("ETH") {
        "ETH"
    } else if u.contains("SOL") {
        "SOL"
    } else if u.contains("XRP") {
        "XRP"
    } else if u.contains("DOGE") {
        "DOGE"
    } else if u.contains("ZEC") {
        "ZEC"
    } else if u.contains("VVV") {
        "VVV"
    } else if u.contains("AAVE") {
        "AAVE"
    } else {
        "OTHER"
    }
}

fn is_correlated_pair(coll_sym: &str, loan_sym: &str) -> bool {
    let fc = asset_family(coll_sym);
    let fl = asset_family(loan_sym);
    fc != "OTHER" && fc == fl
}

fn critical_hf(hf: f64) -> bool {
    hf.is_finite() && (1.0..=1.00005).contains(&hf)
}

fn volatile_critical_hf(hf: f64, correlated: bool) -> bool {
    if !hf.is_finite() {
        return false;
    }
    if correlated {
        critical_hf(hf)
    } else {
        (1.0..=1.006).contains(&hf)
    }
}

pub struct LendingScanner {
    chain_id: u64,
    cfg: LendingConfig,
    mc3_addr: [u8; 20],
    liquidator_hex_lower: Option<String>,
    store_path: PathBuf,
    reconcile_path: PathBuf,
    store: BorrowerStoreFile,
    token_meta: HashMap<[u8; 20], (String, u8, bool)>,
    token_hc_symbols: HashMap<[u8; 20], String>,
    configured_tokens: HashSet<[u8; 20]>,
    morpho_markets: HashMap<[u8; 32], MorphoMarketMeta>,
    morpho_borrow_rates: HashMap<[u8; 32], f64>,
    aave_reserves: HashMap<[u8; 20], Vec<AaveSyncReserve>>,
    euler_vault_assets: HashMap<[u8; 20], [u8; 20]>,
    hot_aave_targets: Vec<HotAaveTarget>,
    hot_morpho_targets: Vec<HotMorphoTarget>,
    hot_euler_targets: Vec<HotEulerTarget>,
    gql_http: reqwest::Client,
    last_gql_sync: Option<Instant>,
    last_logs_poll: Option<Instant>,
    last_hf_poll: Option<Instant>,
    last_hot_poll: Option<Instant>,
    last_critical_poll: Option<Instant>,
    shock_burst_until: Option<Instant>,
    last_burst_poll: Option<Instant>,
    critical: HashSet<MonitorKey>,
    eta_crossings: HashMap<MonitorKey, Instant>,
    last_ws_polled_block: u64,
    seen_liquidatable: HashMap<MonitorKey, u64>,
    last_reconcile_poll: Option<Instant>,
    last_critical_log: Option<Instant>,
    reconcile_backlog: bool,
    cold_sweep: Option<ColdSweepState>,
    harvest_group_cursor: usize,
    last_stats: LendingStats,
}

impl LendingScanner {
    fn configured_borrower_count(&self) -> usize {
        self.cfg
            .protocols
            .iter()
            .filter_map(|p| self.store.protocols.get(&p.name))
            .map(|c| c.borrowers.len())
            .sum()
    }

    pub fn load(
        chain_id: u64,
        cfg: &LendingConfig,
        tokens: &[TokenConfig],
        store_path: impl AsRef<Path>,
        multicall3_address: &str,
    ) -> Result<Self> {
        let mc3_addr = parse_address(multicall3_address)?;
        let path = store_path.as_ref().to_path_buf();
        let store: BorrowerStoreFile = if path.exists() {
            let txt = std::fs::read_to_string(&path)
                .with_context(|| format!("failed to read {}", path.display()))?;
            serde_json::from_str(&txt).unwrap_or_default()
        } else {
            BorrowerStoreFile::default()
        };
        let mut token_meta = HashMap::new();
        let mut token_hc_symbols = HashMap::new();
        let mut configured_tokens = HashSet::new();
        for t in tokens {
            if let Ok(addr) = parse_address(&t.address) {
                token_meta.insert(addr, (t.symbol.clone(), t.decimals, t.is_stable));
                if let Some(ref hc) = t.hc_symbol {
                    token_hc_symbols.insert(addr, hc.to_ascii_uppercase());
                } else {
                    let fam = asset_family(&t.symbol);
                    if fam != "OTHER" && fam != "USD" {
                        token_hc_symbols.insert(addr, fam.to_string());
                    }
                }
                configured_tokens.insert(addr);
            }
        }
        let existing_count: usize = cfg
            .protocols
            .iter()
            .filter_map(|p| store.protocols.get(&p.name))
            .map(|c| c.borrowers.len())
            .sum();
        let gql_http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .user_agent("entropy-mev-bot/1.0")
            .build()?;
        info!(
            chain_id = chain_id,
            store = %path.display(),
            existing_borrowers = existing_count,
            configured_protocols = cfg.protocols.len(),
            morpho_gql_interval_secs = cfg.morpho_gql_interval_secs,
            "loaded Track B lending borrower index"
        );
        let reconcile_path = PathBuf::from(format!("logs/reconcile_{}.jsonl", chain_id));
        Ok(Self {
            chain_id,
            cfg: cfg.clone(),
            mc3_addr,
            liquidator_hex_lower: None,
            store_path: path,
            reconcile_path,
            store,
            token_meta,
            token_hc_symbols,
            configured_tokens,
            morpho_markets: HashMap::new(),
            morpho_borrow_rates: HashMap::new(),
            aave_reserves: HashMap::new(),
            euler_vault_assets: HashMap::new(),
            hot_aave_targets: Vec::new(),
            hot_morpho_targets: Vec::new(),
            hot_euler_targets: Vec::new(),
            gql_http,
            last_gql_sync: None,
            last_logs_poll: None,
            last_hf_poll: None,
            last_hot_poll: None,
            last_critical_poll: None,
            shock_burst_until: None,
            last_burst_poll: None,
            critical: HashSet::new(),
            eta_crossings: HashMap::new(),
            last_ws_polled_block: 0,
            seen_liquidatable: HashMap::new(),
            last_reconcile_poll: None,
            last_critical_log: None,
            reconcile_backlog: false,
            cold_sweep: None,
            harvest_group_cursor: 0,
            last_stats: LendingStats {
                total_borrowers: existing_count,
                ..Default::default()
            },
        })
    }

    pub fn set_liquidator_address(&mut self, addr_opt: Option<&str>) {
        self.liquidator_hex_lower = addr_opt.map(|s| s.trim().to_lowercase());
    }

    pub fn save(&self) -> Result<()> {
        if let Some(parent) = self.store_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = self.store_path.with_extension("json.tmp");
        let json = serde_json::to_string_pretty(&self.store)?;
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, &self.store_path)?;
        Ok(())
    }

    pub fn stats(&self) -> LendingStats {
        self.last_stats.clone()
    }

    fn has_hot_target_for_assets(&self, shocked_assets: &[String]) -> bool {
        if shocked_assets.is_empty() {
            return false;
        }
        let shocked_upper: HashSet<String> =
            shocked_assets.iter().map(|s| s.to_ascii_uppercase()).collect();
        // Major blue-chip shocks (BTC/ETH/HYPE/SOL/AAVE/POL/ARB/LINK/AVAX) affect Aave V3 & Euler V2 hot accounts
        if (!self.hot_aave_targets.is_empty() || !self.hot_euler_targets.is_empty())
            && shocked_upper.iter().any(|a| {
                matches!(
                    a.as_str(),
                    "BTC" | "ETH" | "HYPE" | "SOL" | "AAVE" | "POL" | "ARB" | "LINK" | "AVAX"
                )
            })
        {
            return true;
        }
        // For Morpho Blue, only wake up on shocks matching a hot market's collateral or loan asset
        for mt in &self.hot_morpho_targets {
            if let Some(meta) = self.morpho_markets.get(&mt.market_id) {
                for tok in [meta.params.collateral_token, meta.params.loan_token] {
                    if let Some(hc) = self.token_hc_symbols.get(&tok) {
                        if shocked_upper.contains(hc) {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }

    fn record_seen_liquidatable(&mut self, key: MonitorKey, block: u64) {
        if block == 0 {
            return;
        }
        if self.seen_liquidatable.len() > 20_000 {
            self.seen_liquidatable.clear();
        }
        self.seen_liquidatable
            .entry(key)
            .and_modify(|b| {
                if block < *b {
                    *b = block;
                }
            })
            .or_insert(block);
    }

    fn has_imminent_eta(&mut self, now: Instant) -> bool {
        // Prune crossings that elapsed >15s ago without being refreshed
        self.eta_crossings
            .retain(|_, &mut cross_at| cross_at + Duration::from_secs(15) >= now);
        self.eta_crossings
            .values()
            .any(|&cross_at| cross_at <= now + Duration::from_secs(20))
    }

    async fn ensure_aave_reserves_for_sync(&mut self, cold_rpc: &EvmRpcClient, pool_addr: [u8; 20]) {
        if self.aave_reserves.contains_key(&pool_addr) {
            return;
        }
        let pool_hex = format_address(&pool_addr);
        let Ok((raw, _)) = cold_rpc.eth_call(&pool_hex, &SEL_AAVE_GET_RESERVES_LIST).await else {
            return;
        };
        let Ok(assets) = decode_address_array(&raw) else {
            return;
        };
        if assets.is_empty() {
            return;
        }
        let mut calls = Vec::with_capacity(assets.len() * 2);
        for a in &assets {
            calls.push(Call3 {
                target: pool_addr,
                allow_failure: true,
                call_data: encode_aave_get_reserve_data(a),
            });
            calls.push(Call3 {
                target: *a,
                allow_failure: true,
                call_data: SEL_ERC20_SYMBOL.to_vec(),
            });
        }
        let Some(results) = Self::multicall3_cold_retry(cold_rpc, &calls, 80).await else {
            return;
        };
        let mut metas = Vec::with_capacity(assets.len());
        for (i, a) in assets.iter().enumerate() {
            let rd_res = &results[i * 2];
            let sym_res = &results[i * 2 + 1];
            if !rd_res.success {
                continue;
            }
            let Ok(rd) = decode_aave_reserve_data(&rd_res.return_data) else {
                continue;
            };
            let (sym, dec, is_stable) = if let Some((s, d, st)) = self.token_meta.get(a) {
                (s.clone(), *d, *st)
            } else {
                let s = if sym_res.success {
                    decode_erc20_symbol(&sym_res.return_data)
                        .unwrap_or_else(|_| format!("0x{}", hex::encode(&a[..3])))
                } else {
                    format!("0x{}", hex::encode(&a[..3]))
                };
                let st = s.to_uppercase().contains("USD");
                let d = if rd.decimals > 0 { rd.decimals } else { 18 };
                self.token_meta.insert(*a, (s.clone(), d, st));
                (s, d, st)
            };
            let family = asset_family(&sym);
            metas.push(AaveSyncReserve {
                reserve_id: rd.reserve_id,
                a_token: rd.a_token,
                variable_debt_token: rd.variable_debt_token,
                symbol: sym,
                decimals: dec,
                is_stable,
                family,
            });
        }
        if !metas.is_empty() {
            self.aave_reserves.insert(pool_addr, metas);
        }
    }

    /// Classifies each hot Aave V3 account as correlated/same-asset (`WETH/WETH`, `USDC/USDT`,
    /// `weETH/WETH` E-Mode loops) vs genuinely volatile on FREE `cold_rpc` ($0 paid CU).
    /// Prevents permanent E-Mode/same-asset loops sitting at HF=1.001..1.005 from hammering
    /// paid `hot_rpc` every second or every 250ms L2 block.
    async fn classify_hot_aave_correlation(
        &mut self,
        cold_rpc: &EvmRpcClient,
        usd_prices: &HashMap<String, f64>,
    ) {
        if self.hot_aave_targets.is_empty() {
            return;
        }
        let unique_pools: Vec<[u8; 20]> = {
            let mut s = HashSet::new();
            self.hot_aave_targets
                .iter()
                .map(|t| t.pool_addr)
                .filter(|p| s.insert(*p))
                .collect()
        };
        for pool in unique_pools {
            self.ensure_aave_reserves_for_sync(cold_rpc, pool).await;
        }

        // Batch 1: getUserEMode + getUserConfiguration for all hot Aave targets (2 calls/target)
        let mut calls = Vec::with_capacity(self.hot_aave_targets.len() * 2);
        for t in &self.hot_aave_targets {
            calls.push(Call3 {
                target: t.pool_addr,
                allow_failure: true,
                call_data: encode_aave_get_user_emode(&t.borrower_addr),
            });
            calls.push(Call3 {
                target: t.pool_addr,
                allow_failure: true,
                call_data: encode_aave_get_user_configuration(&t.borrower_addr),
            });
        }
        let Some(results) = Self::multicall3_cold_retry(cold_rpc, &calls, 80).await else {
            return;
        };

        let mut ambiguous_near_critical: Vec<usize> = Vec::new();
        for (i, t) in self.hot_aave_targets.iter_mut().enumerate() {
            let emode_res = &results[i * 2];
            let cfg_res = &results[i * 2 + 1];
            let emode = if emode_res.success && emode_res.return_data.len() >= 32 {
                read_u64_word(&emode_res.return_data, 0).unwrap_or(0)
            } else {
                0
            };
            if emode != 0 {
                t.is_correlated = true;
                continue;
            }
            if cfg_res.success && cfg_res.return_data.len() >= 32 {
                if let Some(reserves) = self.aave_reserves.get(&t.pool_addr) {
                    let mut coll_fams: HashSet<&'static str> = HashSet::new();
                    let mut debt_fams: HashSet<&'static str> = HashSet::new();
                    for r in reserves {
                        if aave_user_using_as_collateral(&cfg_res.return_data, r.reserve_id) {
                            coll_fams.insert(r.family);
                        }
                        if aave_user_is_borrowing(&cfg_res.return_data, r.reserve_id) {
                            debt_fams.insert(r.family);
                        }
                    }
                    if coll_fams.len() == 1
                        && debt_fams.len() == 1
                        && coll_fams == debt_fams
                        && !coll_fams.contains("OTHER")
                    {
                        t.is_correlated = true;
                        continue;
                    }
                }
            }
            t.is_correlated = false;
            if t.last_hf <= 1.015 && ambiguous_near_critical.len() < 20 {
                ambiguous_near_critical.push(i);
            }
        }

        // Batch 2: For the tiny handful of HF <= 1.015 multi-asset accounts (e.g. $780 WETH + $5 ARB
        // dust collateral vs $658 WETH debt), check if >=90% USD on both sides shares one asset family.
        if !ambiguous_near_critical.is_empty() {
            let mut bal_calls: Vec<Call3> = Vec::new();
            let mut slices: Vec<(usize, [u8; 20], usize, usize)> = Vec::new();
            for &idx in &ambiguous_near_critical {
                let pool = self.hot_aave_targets[idx].pool_addr;
                let bor = self.hot_aave_targets[idx].borrower_addr;
                let Some(reserves) = self.aave_reserves.get(&pool) else {
                    continue;
                };
                let start = bal_calls.len();
                for r in reserves {
                    bal_calls.push(Call3 {
                        target: r.a_token,
                        allow_failure: true,
                        call_data: encode_balance_of(&bor),
                    });
                    bal_calls.push(Call3 {
                        target: r.variable_debt_token,
                        allow_failure: true,
                        call_data: encode_balance_of(&bor),
                    });
                }
                slices.push((idx, pool, start, reserves.len()));
            }
            if let Some(bal_res) = Self::multicall3_cold_retry(cold_rpc, &bal_calls, 80).await {
                for (idx, pool, start, rlen) in slices {
                    let Some(reserves) = self.aave_reserves.get(&pool) else {
                        continue;
                    };
                    let mut coll_by_fam: HashMap<&'static str, f64> = HashMap::new();
                    let mut debt_by_fam: HashMap<&'static str, f64> = HashMap::new();
                    let mut tot_coll = 0.0f64;
                    let mut tot_debt = 0.0f64;
                    for j in 0..rlen {
                        let r = &reserves[j];
                        let px = Self::resolve_symbol_usd_price(&r.symbol, r.is_stable, usd_prices);
                        if px <= 0.0 {
                            continue;
                        }
                        let scale = 10f64.powi(r.decimals as i32);
                        let c_r = &bal_res[start + j * 2];
                        let d_r = &bal_res[start + j * 2 + 1];
                        if c_r.success && c_r.return_data.len() >= 32 {
                            let raw = read_u128_word(&c_r.return_data, 0).unwrap_or(0);
                            if raw > 0 {
                                let usd = ((raw as f64) / scale) * px;
                                *coll_by_fam.entry(r.family).or_insert(0.0) += usd;
                                tot_coll += usd;
                            }
                        }
                        if d_r.success && d_r.return_data.len() >= 32 {
                            let raw = read_u128_word(&d_r.return_data, 0).unwrap_or(0);
                            if raw > 0 {
                                let usd = ((raw as f64) / scale) * px;
                                *debt_by_fam.entry(r.family).or_insert(0.0) += usd;
                                tot_debt += usd;
                            }
                        }
                    }
                    if tot_coll > 0.0 && tot_debt > 0.0 {
                        let top_c = coll_by_fam
                            .into_iter()
                            .max_by(|a, b| a.1.total_cmp(&b.1));
                        let top_d = debt_by_fam
                            .into_iter()
                            .max_by(|a, b| a.1.total_cmp(&b.1));
                        if let (Some((fc, vc)), Some((fd, vd))) = (top_c, top_d) {
                            if fc != "OTHER"
                                && fc == fd
                                && (vc / tot_coll) >= 0.90
                                && (vd / tot_debt) >= 0.90
                            {
                                self.hot_aave_targets[idx].is_correlated = true;
                            }
                        }
                    }
                }
            }
        }

        let corr_cnt = self.hot_aave_targets.iter().filter(|t| t.is_correlated).count();
        info!(
            chain_id = self.chain_id,
            hot_aave = self.hot_aave_targets.len(),
            correlated_loops = corr_cnt,
            volatile_aave = self.hot_aave_targets.len().saturating_sub(corr_cnt),
            "[AAVE_CORR_CLASSIFY] classified hot Aave targets on cold RPC ($0 CU)"
        );
    }

    async fn resolve_euler_vault_asset(&mut self, cold_rpc: &EvmRpcClient, vault: [u8; 20]) -> Option<[u8; 20]> {
        if let Some(&a) = self.euler_vault_assets.get(&vault) {
            return Some(a);
        }
        let asset_call = [Call3 {
            target: vault,
            allow_failure: true,
            call_data: SEL_EULER_ASSET.to_vec(),
        }];
        let res = Self::multicall3_cold_retry(cold_rpc, &asset_call, 80).await?;
        let first = res.first()?;
        if !first.success || first.return_data.len() < 32 {
            return None;
        }
        let Ok(asset) = read_address_word(&first.return_data, 0) else {
            return None;
        };
        if !self.token_meta.contains_key(&asset) {
            let calls = vec![
                Call3 { target: asset, allow_failure: true, call_data: SEL_ERC20_SYMBOL.to_vec() },
                Call3 { target: asset, allow_failure: true, call_data: SEL_ERC20_DECIMALS.to_vec() },
            ];
            if let Some(res) = Self::multicall3_cold_retry(cold_rpc, &calls, 80).await {
                let sym = res.first().filter(|r| r.success)
                    .and_then(|r| decode_erc20_symbol(&r.return_data).ok())
                    .unwrap_or_else(|| format!("0x{}", hex::encode(&asset[..3])));
                let dec = res.get(1).filter(|r| r.success)
                    .and_then(|r| decode_erc20_decimals(&r.return_data).ok())
                    .unwrap_or(18);
                let is_stable = sym.to_uppercase().contains("USD");
                self.token_meta.insert(asset, (sym, dec, is_stable));
            }
        }
        self.euler_vault_assets.insert(vault, asset);
        Some(asset)
    }

    async fn refresh_morpho_borrow_rates(
        &mut self,
        cold_rpc: &EvmRpcClient,
        raw_markets: &HashMap<[u8; 32], [u8; 192]>,
    ) {
        let mut reqs: Vec<([u8; 32], Call3)> = Vec::new();
        let mut seen: HashSet<[u8; 32]> = HashSet::new();
        for mt in &self.hot_morpho_targets {
            if !seen.insert(mt.market_id) {
                continue;
            }
            let (Some(meta), Some(raw)) = (
                self.morpho_markets.get(&mt.market_id),
                raw_markets.get(&mt.market_id),
            ) else {
                continue;
            };
            if meta.params.irm == [0u8; 20] {
                continue;
            }
            if let Some(cd) = encode_morpho_borrow_rate_view(&meta.params, raw) {
                reqs.push((
                    mt.market_id,
                    Call3 {
                        target: meta.params.irm,
                        allow_failure: true,
                        call_data: cd,
                    },
                ));
            }
        }
        if reqs.is_empty() {
            return;
        }
        let calls: Vec<Call3> = reqs.iter().map(|(_, c)| c.clone()).collect();
        if let Ok((results, _)) = cold_rpc.multicall3_aggregate3(&calls).await {
            let mut updated = 0usize;
            for ((mid, _), res) in reqs.iter().zip(results.iter()) {
                if res.success && res.return_data.len() >= 32 {
                    if let Ok(rate_wad) = read_u128_word(&res.return_data, 0) {
                        let rate_per_sec = (rate_wad as f64) / 1e18;
                        if rate_per_sec.is_finite() && rate_per_sec > 0.0 {
                            self.morpho_borrow_rates.insert(*mid, rate_per_sec);
                            updated += 1;
                        }
                    }
                }
            }
            if updated > 0 {
                info!(
                    chain_id = self.chain_id,
                    markets = updated,
                    "[MORPHO_IRM_RATES] refreshed per-second borrow rates for ETA crossing tracker ($0 CU)"
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn tick(
        &mut self,
        hot_rpc: &EvmRpcClient,
        cold_rpc: &EvmRpcClient,
        latest_block: u64,
        ws_new_head: bool,
        shocked_assets: &[String],
        usd_prices: &HashMap<String, f64>,
        trigger_hf_threshold: f64,
        hot_watch_hf_threshold: f64,
        hot_poll_interval_secs: u64,
        cold_chunk_delay_ms: u64,
        telemetry: &mut ShadowTelemetry,
    ) -> Result<LendingTickOutcome> {
        let mut outcome = LendingTickOutcome {
            actionable: Vec::new(),
            hot_block_number: None,
            hot_basefee_wei: None,
            hot_rpc_ms: None,
            trigger_source: "none".into(),
        };

        // 1. Hot-watchlist fast path FIRST on relevant price shock + 10s follow-up burst (500ms),
        //    zero-waste WS newHead when critical/ETA-imminent/bursting, and periodic hot cadence!
        let now = Instant::now();
        let has_hot = !self.hot_aave_targets.is_empty()
            || !self.hot_morpho_targets.is_empty()
            || !self.hot_euler_targets.is_empty();
        let shock_relevant = has_hot && self.has_hot_target_for_assets(shocked_assets);
        if shock_relevant {
            self.shock_burst_until = Some(now + Duration::from_secs(10));
        }
        let in_shock_burst = self.shock_burst_until.is_some_and(|u| now < u);
        let eta_imminent = has_hot && self.has_imminent_eta(now);
        let periodic_due = hot_poll_interval_secs > 0
            && has_hot
            && self
                .last_hot_poll
                .map(|t| t.elapsed() >= Duration::from_secs(hot_poll_interval_secs))
                .unwrap_or(true);
        let ws_min_interval = if in_shock_burst || eta_imminent {
            Duration::from_millis(400)
        } else {
            Duration::from_secs(1)
        };
        let ws_fast_due = !periodic_due
            && !shock_relevant
            && ws_new_head
            && latest_block > self.last_ws_polled_block
            && has_hot
            && (!self.critical.is_empty() || eta_imminent || in_shock_burst)
            && self
                .last_critical_poll
                .is_none_or(|t| t.elapsed() >= ws_min_interval);
        let burst_due = !periodic_due
            && !shock_relevant
            && !ws_fast_due
            && has_hot
            && in_shock_burst
            && self
                .last_burst_poll
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(500));
        let eta_poll_due = !periodic_due
            && !shock_relevant
            && !ws_fast_due
            && !burst_due
            && eta_imminent
            && self
                .last_critical_poll
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(500));
        let critical_1s_due = !periodic_due
            && !shock_relevant
            && !ws_fast_due
            && !burst_due
            && !eta_poll_due
            && hot_poll_interval_secs > 1
            && has_hot
            && !self.critical.is_empty()
            && self
                .last_critical_poll
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(1));

        let critical_only = !periodic_due
            && !shock_relevant
            && !burst_due
            && !(ws_fast_due && in_shock_burst)
            && (ws_fast_due || eta_poll_due || critical_1s_due);

        if periodic_due || shock_relevant || ws_fast_due || burst_due || eta_poll_due || critical_1s_due {
            self.last_critical_poll = Some(now);
            if latest_block > 0 {
                self.last_ws_polled_block = self.last_ws_polled_block.max(latest_block);
            }
            if shock_relevant || burst_due || (ws_fast_due && in_shock_burst) {
                self.last_burst_poll = Some(now);
            }
            // Extra shock/burst/WS scans must not push the regular deadline into the future.
            if periodic_due {
                self.last_hot_poll = Some(now);
            }
            let trigger_src = if shock_relevant {
                "shock_immediate"
            } else if ws_fast_due && in_shock_burst {
                "ws_shock_head"
            } else if ws_fast_due && eta_imminent {
                "ws_eta_head"
            } else if ws_fast_due {
                "ws_critical_head"
            } else if burst_due {
                "shock_burst"
            } else if eta_poll_due {
                "eta_imminent"
            } else if periodic_due {
                "periodic_hot"
            } else {
                "critical_1s"
            };
            outcome.trigger_source = trigger_src.to_string();
            let (act, blk_opt, bf_opt, ms) = self
                .poll_hot_watchlist(
                    hot_rpc,
                    critical_only,
                    latest_block,
                    shock_relevant,
                    usd_prices,
                    trigger_hf_threshold,
                    telemetry,
                )
                .await?;
            outcome.hot_block_number = blk_opt;
            outcome.hot_basefee_wei = bf_opt;
            outcome.hot_rpc_ms = Some(ms);
            if let Some(b) = blk_opt {
                self.last_ws_polled_block = self.last_ws_polled_block.max(b);
            }
            if !act.is_empty() {
                outcome.actionable = act;
                return Ok(outcome);
            }
            if shock_relevant || burst_due || ws_fast_due || eta_poll_due {
                return Ok(outcome);
            }
        }

        // 2. Throttled dual-cursor eth_getLogs borrower discovery on FREE cold_rpc
        let eff_block = outcome.hot_block_number.unwrap_or(latest_block);
        let logs_due = self
            .last_logs_poll
            .map(|t| t.elapsed() >= Duration::from_secs(self.cfg.logs_poll_interval_secs))
            .unwrap_or(true);
        if logs_due {
            self.last_logs_poll = Some(Instant::now());
            if let Err(e) = self.harvest_borrowers_once(cold_rpc, eff_block).await {
                warn!("borrower getLogs sweep deferred: {:#}", e);
            }
        }

        // 2b. Periodic FREE Morpho GraphQL full-history sync (captures old loans HF <= 1.35 at $0 Alchemy CU!)
        if self.cfg.morpho_gql_interval_secs > 0 && self.cold_sweep.is_none() {
            let gql_due = self
                .last_gql_sync
                .map(|t| t.elapsed() >= Duration::from_secs(self.cfg.morpho_gql_interval_secs))
                .unwrap_or(true);
            if gql_due {
                self.last_gql_sync = Some(Instant::now());
                if let Err(e) = self.sync_morpho_graphql_once().await {
                    warn!("Morpho GraphQL full-history sync deferred: {:#}", e);
                }
            }
        }

        // 2c. Periodic FREE cold_rpc external liquidation reconciliation (every 300s, $0 Alchemy CU!)
        //     Wait until first cold sweep populates hot lists & Morpho metadata before querying logs.
        if eff_block > 0 && self.cold_sweep.is_none() && self.last_hf_poll.is_some() {
            let rec_due = self
                .last_reconcile_poll
                .map(|t| t.elapsed() >= Duration::from_secs(if self.reconcile_backlog { 15 } else { 300 }))
                .unwrap_or(true);
            if rec_due {
                self.last_reconcile_poll = Some(Instant::now());
                self.reconcile_backlog = self
                    .reconcile_external_liquidations_once(cold_rpc, eff_block, usd_prices)
                    .await;
            }
        }

        // 3. Preemptive chunked cold Multicall3 HF sweep on FREE cold_rpc:
        //    Runs at most 2 chunks (~200 borrowers, ~60ms) per 250ms loop tick so price-shock
        //    hot scans ALWAYS preempt within <=250ms instead of blocking for 6-15 seconds!
        let hf_due = self.cold_sweep.is_some()
            || (!shocked_assets.is_empty() && !has_hot)
            || self
                .last_hf_poll
                .map(|t| t.elapsed() >= Duration::from_secs(self.cfg.hf_poll_interval_secs))
                .unwrap_or(true);
        if hf_due {
            if self.cold_sweep.is_none() {
                self.start_cold_sweep(cold_rpc, eff_block, cold_chunk_delay_ms)
                    .await?;
            }
            let chunk_actionable = self
                .step_cold_sweep(
                    cold_rpc,
                    usd_prices,
                    trigger_hf_threshold,
                    hot_watch_hf_threshold,
                    cold_chunk_delay_ms,
                    2, // max 2 chunks (~60ms) before yielding back to hot path!
                    telemetry,
                )
                .await?;
            if !chunk_actionable.is_empty() {
                outcome.trigger_source = "cold_sweep".into();
                outcome.actionable = chunk_actionable;
            }
            return Ok(outcome);
        }

        Ok(outcome)
    }

    /// Queries Morpho Blue's free public GraphQL API for all historical near-liquidation
    /// positions (`HF <= 1.35`, `borrowShares >= 1`, `borrowAssetsUsd >= 0.85 * min_debt_usd`)
    /// so old loans opened months ago never slip past rolling `eth_getLogs` windows ($0 Alchemy CU!).
    async fn sync_morpho_graphql_once(&mut self) -> Result<()> {
        let morpho_protos: Vec<LendingProtocolConfig> = self
            .cfg
            .protocols
            .iter()
            .filter(|p| p.kind == "morpho_blue")
            .cloned()
            .collect();
        if morpho_protos.is_empty() {
            return Ok(());
        }

        let min_usd = (self.cfg.min_debt_usd * 0.85).max(50.0);
        let mut total_added = 0usize;

        for proto in &morpho_protos {
            let mut proto_added = 0usize;
            let has_allowlist = !proto.market_allowlist.is_empty();
            let allow_lower: Vec<String> = proto
                .market_allowlist
                .iter()
                .map(|m| m.to_lowercase())
                .collect();

            for page in 0..4usize {
                let skip = page * 1000;
                let (query, variables) = if has_allowlist {
                    (
                        "query($chainId: Int!, $first: Int!, $skip: Int!, $markets: [String!]) { \
                           marketPositions(first: $first, skip: $skip, orderBy: HealthFactor, orderDirection: Asc, \
                             where: { chainId_in: [$chainId], marketUniqueKey_in: $markets, borrowShares_gte: 1, healthFactor_lte: 1.65 }) { \
                             items { user { address } market { marketId collateralAsset { address } loanAsset { address } } state { borrowAssetsUsd collateralUsd } } \
                           } \
                         }",
                        serde_json::json!({
                            "chainId": self.chain_id,
                            "first": 1000,
                            "skip": skip,
                            "markets": allow_lower,
                        }),
                    )
                } else {
                    (
                        "query($chainId: Int!, $first: Int!, $skip: Int!) { \
                           marketPositions(first: $first, skip: $skip, orderBy: HealthFactor, orderDirection: Asc, \
                             where: { chainId_in: [$chainId], borrowShares_gte: 1, healthFactor_lte: 1.65 }) { \
                             items { user { address } market { marketId collateralAsset { address } loanAsset { address } } state { borrowAssetsUsd collateralUsd } } \
                           } \
                         }",
                        serde_json::json!({
                            "chainId": self.chain_id,
                            "first": 1000,
                            "skip": skip,
                        }),
                    )
                };

                let resp = self
                    .gql_http
                    .post("https://api.morpho.org/graphql")
                    .json(&serde_json::json!({ "query": query, "variables": variables }))
                    .send()
                    .await?;
                if !resp.status().is_success() {
                    warn!(
                        protocol = %proto.name,
                        status = %resp.status(),
                        "Morpho GraphQL non-200 status"
                    );
                    break;
                }
                let val: serde_json::Value = resp.json().await?;
                let Some(items) = val
                    .pointer("/data/marketPositions/items")
                    .and_then(|v| v.as_array())
                else {
                    break;
                };
                if items.is_empty() {
                    break;
                }
                let entry = self
                    .store
                    .protocols
                    .entry(proto.name.clone())
                    .or_default();
                for it in items {
                    let bor_usd = it
                        .pointer("/state/borrowAssetsUsd")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    let coll_usd = it
                        .pointer("/state/collateralUsd")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    // Skip dust debt and uncollateralized / zero-collateral bad-debt credit lines (e.g. AVLT)
                    if bor_usd < min_usd || coll_usd <= 50.0 {
                        continue;
                    }
                    let Some(c_hex) = it.pointer("/market/collateralAsset/address").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    let Some(l_hex) = it.pointer("/market/loanAsset/address").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    let (Ok(c_addr), Ok(l_addr)) = (parse_address(c_hex), parse_address(l_hex)) else {
                        continue;
                    };
                    if !self.configured_tokens.contains(&c_addr) || !self.configured_tokens.contains(&l_addr) {
                        continue;
                    }
                    let Some(user) = it.pointer("/user/address").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    let Some(mid) = it.pointer("/market/marketId").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    let key = format!("{}:{}", mid.to_lowercase(), user.to_lowercase());
                    if entry.borrowers.insert(key) {
                        proto_added += 1;
                    }
                }
                if items.len() < 1000 {
                    break;
                }
            }
            if proto_added > 0 {
                total_added += proto_added;
                let proto_tot = self
                    .store
                    .protocols
                    .get(&proto.name)
                    .map(|c| c.borrowers.len())
                    .unwrap_or(0);
                info!(
                    chain_id = self.chain_id,
                    protocol = %proto.name,
                    added_old_positions = proto_added,
                    protocol_total = proto_tot,
                    "Morpho GraphQL full-history sync merged historical positions ($0 Alchemy CU)"
                );
            }
        }

        if total_added > 0 {
            self.last_stats.total_borrowers = self.configured_borrower_count();
            let _ = self.save();
        }
        Ok(())
    }

    async fn harvest_borrowers_once(
        &mut self,
        rpc: &EvmRpcClient,
        latest_block: u64,
    ) -> Result<()> {
        if self.cfg.protocols.is_empty() || latest_block == 0 {
            return Ok(());
        }

        // Partition configured protocols by adapter kind ("aave_v3" vs "euler_v2") so each kind
        // maintains independent cursors, topics, and block spans without blocking the other.
        let mut kinds: Vec<String> = Vec::new();
        for p in &self.cfg.protocols {
            if !kinds.iter().any(|k| k == &p.kind) {
                kinds.push(p.kind.clone());
            }
        }
        if kinds.is_empty() {
            return Ok(());
        }

        let num_groups = kinds.len();
        for offset in 0..num_groups {
            let idx = (self.harvest_group_cursor + offset) % num_groups;
            let kind = kinds[idx].clone();
            let group: Vec<LendingProtocolConfig> = self
                .cfg
                .protocols
                .iter()
                .filter(|p| p.kind == kind)
                .cloned()
                .collect();
            // Advance cursor before the RPC call so a transient error in one group never starves others
            self.harvest_group_cursor = (idx + 1) % num_groups;
            if self.harvest_group_once(rpc, latest_block, &kind, &group).await? {
                // On fast chains (e.g. Base 5 blk/s), safe_head advances >15 blocks every poll,
                // which would otherwise starve backward backfill forever. If forward just caught up
                // to safe_head, run one backfill chunk right away (zero-RPC no-op once caught up).
                let _ = self.harvest_group_once(rpc, latest_block, &kind, &group).await;
                return Ok(());
            }
        }
        Ok(())
    }

    async fn harvest_group_once(
        &mut self,
        rpc: &EvmRpcClient,
        latest_block: u64,
        kind: &str,
        group: &[LendingProtocolConfig],
    ) -> Result<bool> {
        if group.is_empty() || latest_block <= 15 {
            return Ok(false);
        }

        // Stay behind WSS/eth_call tip so load-balanced RPC log indexers never reject
        // with `-32602: block range extends beyond current head block`.
        let safe_head = latest_block.saturating_sub(self.cfg.logs_safe_head_lag.max(5));

        let span = group
            .iter()
            .filter_map(|p| p.logs_block_span)
            .min()
            .unwrap_or(self.cfg.logs_block_span)
            .max(50);
        let max_backfill = group
            .iter()
            .filter_map(|p| p.max_backfill_blocks)
            .max()
            .unwrap_or(self.cfg.max_backfill_blocks);
        let floor_block = safe_head.saturating_sub(max_backfill);

        // Initialize cursors for newly added protocols in this group
        let init_cursor = safe_head.saturating_sub(span);
        let mut min_head = u64::MAX;
        let mut max_backfill_cur = 0u64;
        for proto in group {
            let entry = self
                .store
                .protocols
                .entry(proto.name.clone())
                .or_insert_with(|| ProtocolCursor {
                    head_block: init_cursor,
                    backfill_block: init_cursor,
                    borrowers: BTreeSet::new(),
                });
            min_head = min_head.min(entry.head_block);
            max_backfill_cur = max_backfill_cur.max(entry.backfill_block);
        }

        // Choose either forward sweep (catch new events) or backward backfill sweep
        let (from_blk, to_blk, is_forward) = if min_head + 15 < safe_head {
            let from = min_head.saturating_add(1);
            let to = (from.saturating_add(span.saturating_sub(1))).min(safe_head);
            (from, to, true)
        } else if max_backfill_cur > floor_block {
            let to = max_backfill_cur.saturating_sub(1).min(safe_head);
            if to < floor_block {
                return Ok(false);
            }
            let from = to.saturating_sub(span.saturating_sub(1)).max(floor_block);
            (from, to, false)
        } else {
            return Ok(false);
        };

        let addresses: Vec<String> = group.iter().map(|p| p.pool_address.to_lowercase()).collect();
        let (topics, borrower_topic_idx): (&[&str], usize) = match kind {
            "euler_v2" => (&[TOPIC_EULER_V2_BORROW, TOPIC_EULER_V2_REPAY], 1),
            "morpho_blue" => (&[TOPIC_MORPHO_BORROW, TOPIC_MORPHO_REPAY], 2),
            _ => (
                &[
                    TOPIC_AAVE_V3_BORROW,
                    TOPIC_AAVE_V3_REPAY,
                    TOPIC_AAVE_V3_SUPPLY,
                    TOPIC_AAVE_V3_WITHDRAW,
                ],
                2,
            ),
        };

        let allowlist: Vec<String> = if kind == "morpho_blue" {
            group
                .iter()
                .flat_map(|p| p.market_allowlist.iter().map(|m| m.to_lowercase()))
                .collect()
        } else {
            Vec::new()
        };
        let topic1_opt = if allowlist.is_empty() {
            None
        } else {
            Some(allowlist.as_slice())
        };
        let (logs, ms) = rpc
            .eth_get_logs_with_topic1(&addresses, from_blk, to_blk, topics, topic1_opt)
            .await?;

        let mut added = 0usize;
        for lg in &logs {
            if lg.topics.len() <= borrower_topic_idx {
                continue;
            }
            let raw_topic = lg.topics[borrower_topic_idx].trim_start_matches("0x");
            if raw_topic.len() < 40 {
                continue;
            }
            let borrower_addr = format!("0x{}", &raw_topic[raw_topic.len() - 40..]).to_lowercase();
            let entry_key = if kind == "morpho_blue" {
                // Morpho Blue: topics[1] = bytes32 marketId, topics[2] = address onBehalf
                let raw_mid = lg.topics[1].trim_start_matches("0x");
                if raw_mid.len() != 64 {
                    continue;
                }
                format!("0x{}:{}", raw_mid.to_lowercase(), borrower_addr)
            } else {
                borrower_addr
            };
            let pool_addr = lg.address.to_lowercase();
            if let Some(proto) = group
                .iter()
                .find(|p| p.pool_address.eq_ignore_ascii_case(&pool_addr))
            {
                if let Some(cur) = self.store.protocols.get_mut(&proto.name) {
                    if cur.borrowers.insert(entry_key) {
                        added += 1;
                    }
                }
            }
        }

        for proto in group {
            if let Some(cur) = self.store.protocols.get_mut(&proto.name) {
                if is_forward {
                    cur.head_block = cur.head_block.max(to_blk);
                } else {
                    cur.backfill_block = cur.backfill_block.min(from_blk);
                }
            }
        }

        let total = self.configured_borrower_count();
        self.last_stats.total_borrowers = total;
        let _ = self.save();
        if added > 0 {
            // Goal B Phase 3: when live forward logs discover brand-new borrowers, accelerate the
            // next free cold_rpc HF sweep (if none is running and >45s since last sweep) so fresh
            // high-LTV positions enter `hot_list` quickly instead of waiting a full poll interval.
            if is_forward && self.cold_sweep.is_none() {
                if let Some(last) = self.last_hf_poll {
                    if last.elapsed() >= Duration::from_secs(45) {
                        self.last_hf_poll = None;
                    }
                }
            }
            info!(
                kind = kind,
                mode = if is_forward { "forward" } else { "backfill" },
                from = from_blk,
                to = to_blk,
                logs = logs.len(),
                new_borrowers = added,
                total_borrowers = total,
                rpc_ms = format!("{:.1}", ms),
                "Track B borrower index updated"
            );
        }
        Ok(true)
    }

    async fn multicall3_cold_retry(
        rpc: &EvmRpcClient,
        calls: &[Call3],
        pace_ms: u64,
    ) -> Option<Vec<mev_core::abi::Call3Result>> {
        for attempt in 0..4u64 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(900 * attempt)).await;
            } else if pace_ms > 0 {
                tokio::time::sleep(Duration::from_millis(pace_ms.min(600))).await;
            }
            match rpc.multicall3_aggregate3(calls).await {
                Ok((res, _)) => return Some(res),
                Err(e) => {
                    if attempt == 3 {
                        warn!("cold Multicall3 metadata batch failed after retries: {:#}", e);
                    }
                }
            }
        }
        None
    }

    async fn ensure_morpho_markets_loaded(
        &mut self,
        rpc: &EvmRpcClient,
        morpho_addr: [u8; 20],
        market_ids: &[[u8; 32]],
        pace_ms: u64,
    ) {
        let missing: Vec<[u8; 32]> = market_ids
            .iter()
            .copied()
            .filter(|id| !self.morpho_markets.contains_key(id))
            .collect();
        if missing.is_empty() {
            return;
        }

        let mut decoded_params: Vec<([u8; 32], mev_core::abi::DecodedMorphoMarketParams)> =
            Vec::new();
        let mut unknown_tokens: Vec<[u8; 20]> = Vec::new();
        let mut seen_unknown: HashSet<[u8; 20]> = HashSet::new();

        for chunk in missing.chunks(60) {
            let calls: Vec<Call3> = chunk
                .iter()
                .map(|mid| Call3 {
                    target: morpho_addr,
                    allow_failure: true,
                    call_data: encode_morpho_id_to_market_params(mid),
                })
                .collect();
            let Some(results) = Self::multicall3_cold_retry(rpc, &calls, pace_ms).await else {
                continue;
            };
            for (mid, res) in chunk.iter().zip(results.iter()) {
                if !res.success {
                    continue;
                }
                if let Ok(mp) = decode_morpho_market_params(&res.return_data) {
                    for tok in [mp.loan_token, mp.collateral_token] {
                        if !self.token_meta.contains_key(&tok) && seen_unknown.insert(tok) {
                            unknown_tokens.push(tok);
                        }
                    }
                    decoded_params.push((*mid, mp));
                }
            }
        }

        // Resolve symbol() and decimals() for any non-canonical Morpho market tokens in 1 Multicall3 batch
        for chunk in unknown_tokens.chunks(40) {
            let mut calls = Vec::with_capacity(chunk.len() * 2);
            for tok in chunk {
                calls.push(Call3 {
                    target: *tok,
                    allow_failure: true,
                    call_data: SEL_ERC20_SYMBOL.to_vec(),
                });
                calls.push(Call3 {
                    target: *tok,
                    allow_failure: true,
                    call_data: SEL_ERC20_DECIMALS.to_vec(),
                });
            }
            if let Some(results) = Self::multicall3_cold_retry(rpc, &calls, pace_ms).await {
                for (i, tok) in chunk.iter().enumerate() {
                    let sym_res = &results[i * 2];
                    let dec_res = &results[i * 2 + 1];
                    let sym = if sym_res.success {
                        decode_erc20_symbol(&sym_res.return_data)
                            .unwrap_or_else(|_| format!("0x{}", hex::encode(&tok[..3])))
                    } else {
                        format!("0x{}", hex::encode(&tok[..3]))
                    };
                    let dec = if dec_res.success {
                        decode_erc20_decimals(&dec_res.return_data).unwrap_or(18)
                    } else {
                        18
                    };
                    let is_stable = sym.to_uppercase().contains("USD");
                    self.token_meta.insert(*tok, (sym, dec, is_stable));
                }
            }
        }

        let newly_loaded = decoded_params.len();
        for (mid, mp) in decoded_params {
            let (loan_symbol, loan_decimals, loan_is_stable) = self
                .token_meta
                .get(&mp.loan_token)
                .cloned()
                .unwrap_or_else(|| (format!("0x{}", hex::encode(&mp.loan_token[..3])), 18, false));
            let (coll_symbol, coll_decimals) = self
                .token_meta
                .get(&mp.collateral_token)
                .map(|(s, d, _)| (s.clone(), *d))
                .unwrap_or_else(|| (format!("0x{}", hex::encode(&mp.collateral_token[..3])), 18));
            self.morpho_markets.insert(
                mid,
                MorphoMarketMeta {
                    params: mp,
                    loan_symbol,
                    loan_decimals,
                    loan_is_stable,
                    coll_symbol,
                    coll_decimals,
                    lltv: mp.lltv,
                },
            );
        }
        if newly_loaded > 0 {
            info!(
                newly_loaded = newly_loaded,
                total_morpho_markets = self.morpho_markets.len(),
                "resolved Morpho Blue market metadata"
            );
        }
    }

    fn resolve_symbol_usd_price(
        symbol: &str,
        is_stable: bool,
        usd_prices: &HashMap<String, f64>,
    ) -> f64 {
        if is_stable {
            return 1.0;
        }
        if let Some(&px) = usd_prices.get(symbol) {
            if px > 0.0 && px.is_finite() {
                return px;
            }
        }
        let u = symbol.to_uppercase();
        if u.contains("USD") || u.contains("DAI") || u == "GHO" {
            return 1.0;
        }
        if u.contains("EUR") {
            return usd_prices.get("EURC").copied().unwrap_or(1.05);
        }
        if u.contains("HYPE") {
            return usd_prices
                .get("WHYPE")
                .or_else(|| usd_prices.get("HYPE"))
                .copied()
                .unwrap_or(0.0);
        }
        if u.contains("BTC") {
            return usd_prices
                .get("cbBTC")
                .or_else(|| usd_prices.get("WBTC"))
                .or_else(|| usd_prices.get("UBTC"))
                .or_else(|| usd_prices.get("BTC"))
                .copied()
                .unwrap_or(0.0);
        }
        if u.contains("ETH") {
            return usd_prices
                .get("WETH")
                .or_else(|| usd_prices.get("UETH"))
                .or_else(|| usd_prices.get("ETH"))
                .copied()
                .unwrap_or(0.0);
        }
        if u.contains("SOL") {
            return usd_prices
                .get("SOL")
                .or_else(|| usd_prices.get("USOL"))
                .copied()
                .unwrap_or(0.0);
        }
        if u.contains("VVV") {
            return usd_prices.get("VVV").copied().unwrap_or(0.0);
        }
        if u.contains("AAVE") {
            return usd_prices.get("AAVE").copied().unwrap_or(0.0);
        }
        if u.contains("XRP") {
            return usd_prices
                .get("cbXRP")
                .or_else(|| usd_prices.get("XRP"))
                .copied()
                .unwrap_or(0.0);
        }
        if u.contains("DOGE") {
            return usd_prices
                .get("cbDOGE")
                .or_else(|| usd_prices.get("DOGE"))
                .copied()
                .unwrap_or(0.0);
        }
        if u.contains("ZEC") {
            return usd_prices
                .get("cbZEC")
                .or_else(|| usd_prices.get("ZEC"))
                .copied()
                .unwrap_or(0.0);
        }
        if u.contains("POL") || u.contains("MATIC") {
            return usd_prices
                .get("WPOL")
                .or_else(|| usd_prices.get("POL"))
                .copied()
                .unwrap_or(0.0);
        }
        if u == "ARB" {
            return usd_prices.get("ARB").copied().unwrap_or(0.0);
        }
        if u == "LINK" {
            return usd_prices.get("LINK").copied().unwrap_or(0.0);
        }
        0.0
    }

    fn resolve_morpho_loan_usd_price(
        meta: &MorphoMarketMeta,
        usd_prices: &HashMap<String, f64>,
    ) -> f64 {
        Self::resolve_symbol_usd_price(&meta.loan_symbol, meta.loan_is_stable, usd_prices)
    }

    // Each configured event source advances independently. Retry gaps sooner
    // than the normal 5-minute interval, one bounded page per pool per tick.
    async fn reconcile_external_liquidations_once(
        &mut self,
        cold_rpc: &EvmRpcClient,
        latest_block: u64,
        usd_prices: &HashMap<String, f64>,
    ) -> bool {
        let safe_head = latest_block.saturating_sub(self.cfg.logs_safe_head_lag.max(10));
        if safe_head == 0 {
            return false;
        }
        let mut backlog = false;
        for proto in self.cfg.protocols.clone() {
            if !matches!(proto.kind.as_str(), "aave_v3" | "morpho_blue" | "euler_v2") {
                continue;
            }
            match self.reconcile_pool(cold_rpc, &proto, safe_head, usd_prices).await {
                Ok(more) => backlog |= more,
                Err(e) => {
                    backlog = true;
                    warn!(protocol = %proto.name, "liquidation audit paused, retrying uncommitted range: {:#}", e);
                }
            }
        }
        backlog
    }

    async fn reconcile_pool(
        &mut self,
        cold_rpc: &EvmRpcClient,
        proto: &LendingProtocolConfig,
        safe_head: u64,
        usd_prices: &HashMap<String, f64>,
    ) -> Result<bool> {
        let span = proto.logs_block_span.unwrap_or(self.cfg.logs_block_span).clamp(1, 20_000);
        let pool_addr = parse_address(&proto.pool_address)?;
        let checkpoint = checkpoint_path(&self.reconcile_path, &pool_addr);
        let mut progress = Coverage::begin(&checkpoint, &proto.name, safe_head, span)?;
        let from_blk = progress.next_block;
        if from_blk > safe_head {
            return Ok(from_blk <= progress.safe_head);
        }
        let to_blk = from_blk.saturating_add(span - 1).min(safe_head);
        let is_morpho = proto.kind == "morpho_blue";
        let is_euler = proto.kind == "euler_v2";
        let topic = if is_morpho {
            TOPIC_MORPHO_LIQUIDATE
        } else if is_euler {
            TOPIC_EULER_V2_LIQUIDATE
        } else {
            TOPIC_AAVE_V3_LIQUIDATION_CALL
        };
        let (logs, _) = cold_rpc
            .eth_get_logs(std::slice::from_ref(&proto.pool_address), from_blk, to_blk, &[topic])
            .await?;
        let mut records: Vec<ExternalLiqRecord> = Vec::new();
        let now_ms = chrono::Utc::now().timestamp_millis();
        let our_liq_lower = self.liquidator_hex_lower.clone().unwrap_or_default();

        for lg in &logs {
            let (exp_topics, exp_words) = if is_morpho {
                (4, 5)
            } else if is_euler {
                (3, 3)
            } else {
                (4, 4)
            };
            let (blk, log_index) = validate_log(
                lg, &proto.pool_address, topic, from_blk, to_blk, exp_topics, exp_words,
            )?;
            if is_morpho {
                let mid_hex = lg.topics[1].to_lowercase();
                let raw_caller = lg.topics[2].trim_start_matches("0x");
                let raw_bor = lg.topics[3].trim_start_matches("0x");
                let caller = format!("0x{}", &raw_caller[raw_caller.len() - 40..]).to_lowercase();
                let borrower = format!("0x{}", &raw_bor[raw_bor.len() - 40..]).to_lowercase();
                let raw_data = hex::decode(lg.data.trim_start_matches("0x")).unwrap_or_default();
                let repaid_raw = if raw_data.len() >= 32 {
                    read_u128_word(&raw_data, 0).unwrap_or(0)
                } else {
                    0
                };
                let in_allowlist = proto.market_allowlist.is_empty()
                    || proto
                        .market_allowlist
                        .iter()
                        .any(|m| m.eq_ignore_ascii_case(&mid_hex));

                // Resolve market metadata if known
                let mid_bytes = parse_bytes32(&mid_hex).ok();
                if in_allowlist {
                    if let (Some(mid_b), Ok(m_addr)) = (mid_bytes, parse_address(&proto.pool_address)) {
                        if !self.morpho_markets.contains_key(&mid_b) {
                            self.ensure_morpho_markets_loaded(cold_rpc, m_addr, &[mid_b], 200)
                                .await;
                        }
                    }
                }

                let (pair, repaid_usd, est_bonus_usd, is_routable) = if let Some(meta) =
                    mid_bytes.and_then(|b| self.morpho_markets.get(&b))
                {
                    let scale = 10f64.powi(meta.loan_decimals as i32);
                    let px = Self::resolve_morpho_loan_usd_price(meta, usd_prices);
                    let rep_usd = ((repaid_raw as f64) / scale) * px;
                    let bonus_bps = morpho_lif_bonus_bps(meta.lltv);
                    let est_bonus = rep_usd * (bonus_bps / 10_000.0);
                    let routable = self.configured_tokens.contains(&meta.params.collateral_token)
                        && self.configured_tokens.contains(&meta.params.loan_token);
                    (
                        format!("{}/{}", meta.coll_symbol, meta.loan_symbol),
                        rep_usd,
                        est_bonus,
                        routable,
                    )
                } else {
                    (
                        format!("mkt:{}", &mid_hex[..mid_hex.len().min(10)]),
                        0.0,
                        0.0,
                        // If metadata failed to load, leave routability open so it surfaces as `unpriced`.
                        true,
                    )
                };

                let idx_key = format!("{}:{}", mid_hex, borrower);
                let in_borrower_index = self
                    .store
                    .protocols
                    .get(&proto.name)
                    .map(|c| c.borrowers.contains(&idx_key))
                    .unwrap_or(false);
                let in_hot_list = mid_bytes
                    .map(|mb| {
                        self.hot_morpho_targets
                            .iter()
                            .any(|h| h.market_id == mb && h.borrower_hex.eq_ignore_ascii_case(&borrower))
                    })
                    .unwrap_or(false);

                let is_ours = !our_liq_lower.is_empty() && caller == our_liq_lower;
                let classification = classify_external_liquidation(
                    is_ours,
                    in_allowlist,
                    is_routable,
                    repaid_usd,
                    self.cfg.min_debt_usd,
                    est_bonus_usd,
                    in_borrower_index,
                );

                let first_seen_block = parse_address(&proto.pool_address)
                    .ok()
                    .and_then(|pool_a| parse_address(&borrower).ok().map(|bor_a| (pool_a, bor_a)))
                    .and_then(|(pool_a, bor_a)| {
                        self.seen_liquidatable.get(&(pool_a, mid_bytes, bor_a)).copied()
                    });
                let recognized_before_opponent = first_seen_block.is_some_and(|b| b < blk);

                records.push(ExternalLiqRecord {
                    ts_ms: now_ms,
                    chain_id: self.chain_id,
                    block: blk,
                    tx_hash: lg.transaction_hash.to_lowercase(),
                    log_index,
                    protocol: proto.name.clone(),
                    market_id: Some(mid_hex),
                    pair,
                    borrower,
                    caller,
                    repaid_usd: (repaid_usd * 100.0).round() / 100.0,
                    est_bonus_usd: (est_bonus_usd * 100.0).round() / 100.0,
                    in_allowlist,
                    is_routable,
                    in_borrower_index,
                    in_hot_list,
                    recognized_before_opponent,
                    first_seen_block,
                    classification: classification.to_string(),
                });
            } else if is_euler {
                // Euler V2 EVK: Liquidate(address indexed liquidator, address indexed violator, address collateral, uint256 repayAssets, uint256 yieldBalance)
                let raw_caller = lg.topics[1].trim_start_matches("0x");
                let raw_bor = lg.topics[2].trim_start_matches("0x");
                let caller = format!("0x{}", &raw_caller[raw_caller.len() - 40..]).to_lowercase();
                let borrower = format!("0x{}", &raw_bor[raw_bor.len() - 40..]).to_lowercase();
                let raw_data = hex::decode(lg.data.trim_start_matches("0x")).unwrap_or_default();
                let coll_vault_opt = read_address_word(&raw_data, 0).ok();
                let repay_raw = read_u128_word(&raw_data, 32).unwrap_or(0);

                let debt_asset_opt = self.resolve_euler_vault_asset(cold_rpc, pool_addr).await;
                let coll_asset_opt = if let Some(cv) = coll_vault_opt {
                    self.resolve_euler_vault_asset(cold_rpc, cv).await
                } else {
                    None
                };
                if debt_asset_opt.is_none() || (coll_vault_opt.is_some() && coll_asset_opt.is_none()) {
                    anyhow::bail!(
                        "transient Euler vault asset lookup failure for {} at block {}; retrying uncommitted range",
                        proto.name,
                        blk
                    );
                }
                let is_routable = coll_asset_opt.is_some_and(|a| self.configured_tokens.contains(&a))
                    && debt_asset_opt.is_some_and(|a| self.configured_tokens.contains(&a));
                let coll_sym = coll_asset_opt
                    .and_then(|a| self.token_meta.get(&a))
                    .map(|(s, _, _)| s.clone())
                    .unwrap_or_else(|| {
                        coll_vault_opt
                            .map(|cv| format!("0x{}", hex::encode(&cv[..4])))
                            .unwrap_or_else(|| "unknown".into())
                    });
                let (debt_sym, debt_dec, debt_stable) = debt_asset_opt
                    .and_then(|a| self.token_meta.get(&a))
                    .cloned()
                    .unwrap_or_else(|| (proto.name.clone(), 18, false));
                let debt_px = Self::resolve_symbol_usd_price(&debt_sym, debt_stable, usd_prices);
                let repaid_usd = ((repay_raw as f64) / 10f64.powi(debt_dec as i32)) * debt_px;
                let est_bonus_usd = repaid_usd * (self.cfg.default_liq_bonus_bps / 10_000.0);

                let in_borrower_index = self
                    .store
                    .protocols
                    .get(&proto.name)
                    .map(|c| c.borrowers.contains(&borrower))
                    .unwrap_or(false);
                let in_hot_list = self
                    .hot_euler_targets
                    .iter()
                    .any(|h| h.vault_addr == pool_addr && h.borrower_hex.eq_ignore_ascii_case(&borrower));
                let is_ours = !our_liq_lower.is_empty() && caller == our_liq_lower;
                let classification = classify_external_liquidation(
                    is_ours,
                    true,
                    is_routable,
                    repaid_usd,
                    self.cfg.min_debt_usd,
                    est_bonus_usd,
                    in_borrower_index,
                );
                let first_seen_block = parse_address(&borrower)
                    .ok()
                    .and_then(|bor_a| self.seen_liquidatable.get(&(pool_addr, None, bor_a)).copied());
                let recognized_before_opponent = first_seen_block.is_some_and(|b| b < blk);

                records.push(ExternalLiqRecord {
                    ts_ms: now_ms,
                    chain_id: self.chain_id,
                    block: blk,
                    tx_hash: lg.transaction_hash.to_lowercase(),
                    log_index,
                    protocol: proto.name.clone(),
                    market_id: None,
                    pair: format!("{}/{}", coll_sym, debt_sym),
                    borrower,
                    caller,
                    repaid_usd: (repaid_usd * 100.0).round() / 100.0,
                    est_bonus_usd: (est_bonus_usd * 100.0).round() / 100.0,
                    in_allowlist: true,
                    is_routable,
                    in_borrower_index,
                    in_hot_list,
                    recognized_before_opponent,
                    first_seen_block,
                    classification: classification.to_string(),
                });
            } else {
                let raw_coll = lg.topics[1].trim_start_matches("0x");
                let raw_debt = lg.topics[2].trim_start_matches("0x");
                let raw_bor = lg.topics[3].trim_start_matches("0x");
                let coll_hex = format!("0x{}", &raw_coll[raw_coll.len() - 40..]).to_lowercase();
                let debt_hex = format!("0x{}", &raw_debt[raw_debt.len() - 40..]).to_lowercase();
                let borrower = format!("0x{}", &raw_bor[raw_bor.len() - 40..]).to_lowercase();
                let raw_data = hex::decode(lg.data.trim_start_matches("0x")).unwrap_or_default();
                let debt_raw = if raw_data.len() >= 32 {
                    read_u128_word(&raw_data, 0).unwrap_or(0)
                } else {
                    0
                };
                let caller = if raw_data.len() >= 96 {
                    format!("0x{}", hex::encode(&raw_data[76..96])).to_lowercase()
                } else {
                    String::new()
                };
                let coll_addr_opt = parse_address(&coll_hex).ok();
                let debt_addr_opt = parse_address(&debt_hex).ok();
                let is_routable = coll_addr_opt.is_some_and(|a| self.configured_tokens.contains(&a))
                    && debt_addr_opt.is_some_and(|a| self.configured_tokens.contains(&a));
                let coll_sym = coll_addr_opt
                    .and_then(|a| self.token_meta.get(&a))
                    .map(|(s, _, _)| s.clone())
                    .unwrap_or_else(|| coll_hex[..10].to_string());
                let (debt_sym, debt_dec, debt_stable) = debt_addr_opt
                    .and_then(|a| self.token_meta.get(&a))
                    .cloned()
                    .unwrap_or_else(|| (debt_hex[..10].to_string(), 18, false));
                let debt_px = Self::resolve_symbol_usd_price(&debt_sym, debt_stable, usd_prices);
                let repaid_usd = ((debt_raw as f64) / 10f64.powi(debt_dec as i32)) * debt_px;
                let est_bonus_usd = repaid_usd * (self.cfg.default_liq_bonus_bps / 10_000.0);

                let in_borrower_index = self
                    .store
                    .protocols
                    .get(&proto.name)
                    .map(|c| c.borrowers.contains(&borrower))
                    .unwrap_or(false);
                let in_hot_list = self
                    .hot_aave_targets
                    .iter()
                    .any(|h| h.borrower_hex.eq_ignore_ascii_case(&borrower));

                let is_ours = !our_liq_lower.is_empty() && caller == our_liq_lower;
                let classification = classify_external_liquidation(
                    is_ours,
                    true,
                    is_routable,
                    repaid_usd,
                    self.cfg.min_debt_usd,
                    est_bonus_usd,
                    in_borrower_index,
                );

                let first_seen_block = parse_address(&proto.pool_address)
                    .ok()
                    .and_then(|pool_a| parse_address(&borrower).ok().map(|bor_a| (pool_a, bor_a)))
                    .and_then(|(pool_a, bor_a)| {
                        self.seen_liquidatable.get(&(pool_a, None, bor_a)).copied()
                    });
                let recognized_before_opponent = first_seen_block.is_some_and(|b| b < blk);

                records.push(ExternalLiqRecord {
                    ts_ms: now_ms,
                    chain_id: self.chain_id,
                    block: blk,
                    tx_hash: lg.transaction_hash.to_lowercase(),
                    log_index,
                    protocol: proto.name.clone(),
                    market_id: None,
                    pair: format!("{}/{}", coll_sym, debt_sym),
                    borrower,
                    caller,
                    repaid_usd: (repaid_usd * 100.0).round() / 100.0,
                    est_bonus_usd: (est_bonus_usd * 100.0).round() / 100.0,
                    in_allowlist: true,
                    is_routable,
                    in_borrower_index,
                    in_hot_list,
                    recognized_before_opponent,
                    first_seen_block,
                    classification: classification.to_string(),
                });
            }
        }

        progress.commit(&checkpoint, &self.reconcile_path, to_blk, &records)?;
        if !records.is_empty() {
            let ours = records.iter().filter(|r| r.classification == "ours_executed").count();
            let missed = records.iter().filter(|r| r.classification == "missed_in_scope").count();
            let not_idx = records.iter().filter(|r| r.classification == "not_indexed_borrower").count();
            let dust = records
                .iter()
                .filter(|r| r.classification == "below_min_profit" || r.classification == "small_repayment")
                .count();
            let oos = records
                .iter()
                .filter(|r| r.classification == "not_in_allowlist" || r.classification == "unroutable_market")
                .count();
            info!(
                chain_id = self.chain_id,
                from = from_blk,
                to = to_blk,
                total_events = records.len(),
                ours = ours,
                missed_in_scope = missed,
                not_indexed = not_idx,
                below_threshold = dust,
                out_of_allowlist = oos,
                "[LIQ_RECONCILE] external chain liquidations audited ($0 Alchemy CU)"
            );
        }

        Ok(to_blk < progress.safe_head)
    }

    /// Initializes a new preemptive chunked cold-sweep session on FREE `cold_rpc`.
    /// Cache static parameters only. Dynamic market and borrower reads share a block.
    async fn start_cold_sweep(
        &mut self,
        rpc: &EvmRpcClient,
        block_number: u64,
        cold_chunk_delay_ms: u64,
    ) -> Result<()> {
        let mut targets: Vec<PollTarget> = Vec::new();
        let mut morpho_targets: Vec<MorphoPollTarget> = Vec::new();
        let mut morpho_markets_by_pool: HashMap<[u8; 20], HashSet<[u8; 32]>> = HashMap::new();

        for proto in &self.cfg.protocols {
            let pool_addr = parse_address(&proto.pool_address)?;
            if let Some(cur) = self.store.protocols.get(&proto.name) {
                if proto.kind == "morpho_blue" {
                    for entry in &cur.borrowers {
                        let Some((mid_hex, b_hex)) = entry.split_once(':') else {
                            continue;
                        };
                        if let (Ok(market_id), Ok(borrower_addr)) =
                            (parse_bytes32(mid_hex), parse_address(b_hex))
                        {
                            morpho_markets_by_pool
                                .entry(pool_addr)
                                .or_default()
                                .insert(market_id);
                            morpho_targets.push(MorphoPollTarget {
                                proto_name: proto.name.clone(),
                                flashloan_fee_bps: proto.flashloan_fee_bps,
                                morpho_addr: pool_addr,
                                market_id,
                                borrower_addr,
                                borrower_hex: b_hex.to_string(),
                            });
                        }
                    }
                } else {
                    for b in &cur.borrowers {
                        if let Ok(borrower_addr) = parse_address(b) {
                            targets.push(PollTarget {
                                proto_name: proto.name.clone(),
                                proto_kind: proto.kind.clone(),
                                flashloan_fee_bps: proto.flashloan_fee_bps,
                                pool_addr,
                                borrower_addr,
                                borrower_hex: b.clone(),
                            });
                        }
                    }
                }
            }
        }
        if targets.is_empty() && morpho_targets.is_empty() {
            self.last_hf_poll = Some(Instant::now());
            return Ok(());
        }

        for (&morpho_addr, mids_set) in &morpho_markets_by_pool {
            let mids: Vec<[u8; 32]> = mids_set.iter().copied().collect();
            self.ensure_morpho_markets_loaded(rpc, morpho_addr, &mids, cold_chunk_delay_ms)
                .await;
        }

        self.cold_sweep = Some(ColdSweepState {
            block_number,
            targets,
            morpho_targets,
            aave_cursor: 0,
            morpho_cursor: 0,
            failed_morpho_markets: HashSet::new(),
            active_debt_borrowers: 0,
            candidates: Vec::new(),
            new_hot_aave: Vec::new(),
            new_hot_morpho: Vec::new(),
            new_hot_euler: Vec::new(),
            morpho_raw_markets: HashMap::new(),
            lowest_hf: None,
            prune_entries: Vec::new(),
            ok_chunks: 0,
            failed_chunks: 0,
            chunk_retries: 0,
            last_chunk_at: None,
            backoff_until: None,
            started_at: Instant::now(),
        });
        Ok(())
    }

    /// Processes at most `max_chunks` (1 when `cold_chunk_delay_ms >= 200`, else up to 2) of the
    /// in-flight cold sweep WITHOUT sleeping across ticks so the 250ms main loop ALWAYS yields
    /// immediately to HyperCore price shocks & hot-list polls! Retries rate-limited chunks with
    /// non-blocking backoff instead of dropping borrowers.
    #[allow(clippy::too_many_arguments)]
    async fn step_cold_sweep(
        &mut self,
        rpc: &EvmRpcClient,
        usd_prices: &HashMap<String, f64>,
        trigger_hf_threshold: f64,
        hot_watch_hf_threshold: f64,
        cold_chunk_delay_ms: u64,
        max_chunks: usize,
        telemetry: &mut ShadowTelemetry,
    ) -> Result<Vec<ActionableLiquidation>> {
        let Some(mut sw) = self.cold_sweep.take() else {
            return Ok(Vec::new());
        };
        let now = Instant::now();
        if sw.backoff_until.map(|t| now < t).unwrap_or(false) {
            self.cold_sweep = Some(sw);
            return Ok(Vec::new());
        }
        if cold_chunk_delay_ms > 0
            && sw
                .last_chunk_at
                .map(|t| t.elapsed() < Duration::from_millis(cold_chunk_delay_ms))
                .unwrap_or(false)
        {
            self.cold_sweep = Some(sw);
            return Ok(Vec::new());
        }

        let eff_max_chunks = if cold_chunk_delay_ms >= 200 {
            1
        } else {
            max_chunks.max(1)
        };
        let mut actionable: Vec<ActionableLiquidation> = Vec::new();
        let mut chunks_this_tick = 0usize;

        // 1. Step through Aave V3 + Euler V2 chunks
        while sw.aave_cursor < sw.targets.len() && chunks_this_tick < eff_max_chunks {
            if chunks_this_tick > 0 && cold_chunk_delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(cold_chunk_delay_ms)).await;
            }
            let end = (sw.aave_cursor + 100).min(sw.targets.len());
            let chunk = &sw.targets[sw.aave_cursor..end];
            chunks_this_tick += 1;

            let calls: Vec<Call3> = chunk
                .iter()
                .map(|t| {
                    let call_data = match t.proto_kind.as_str() {
                        "euler_v2" => encode_euler_account_liquidity(&t.borrower_addr, true),
                        _ => encode_get_user_account_data(&t.borrower_addr),
                    };
                    Call3 {
                        target: t.pool_addr,
                        allow_failure: true,
                        call_data,
                    }
                })
                .collect();

            sw.last_chunk_at = Some(Instant::now());
            let (results, _ms) = match rpc.multicall3_aggregate3(&calls).await {
                Ok(r) => {
                    sw.ok_chunks += 1;
                    sw.chunk_retries = 0;
                    sw.backoff_until = None;
                    sw.aave_cursor = end;
                    r
                }
                Err(e) => {
                    sw.chunk_retries = sw.chunk_retries.saturating_add(1);
                    if sw.chunk_retries >= 4 {
                        warn!("lending HF Multicall3 chunk skipped after 4 retries: {:#}", e);
                        sw.failed_chunks += 1;
                        sw.chunk_retries = 0;
                        sw.aave_cursor = end;
                    } else {
                        let wait_ms = 1000u64 * (sw.chunk_retries as u64);
                        sw.backoff_until = Some(Instant::now() + Duration::from_millis(wait_ms));
                    }
                    self.cold_sweep = Some(sw);
                    return Ok(actionable);
                }
            };

            let mut newly_seen_liq: Vec<(MonitorKey, u64)> = Vec::new();
            for (t, res) in chunk.iter().zip(results.iter()) {
                if !res.success {
                    continue;
                }
                let acct = match t.proto_kind.as_str() {
                    "euler_v2" => {
                        if res.return_data.len() < 64 {
                            continue;
                        }
                        match decode_euler_account_liquidity(&res.return_data) {
                            Ok(a) => a,
                            Err(_) => continue,
                        }
                    }
                    _ => {
                        if res.return_data.len() < 192 {
                            continue;
                        }
                        match decode_aave_user_account_data(&res.return_data) {
                            Ok(a) => a,
                            Err(_) => continue,
                        }
                    }
                };
                if acct.total_debt_usd >= self.cfg.min_debt_usd && acct.health_factor.is_finite() {
                    sw.active_debt_borrowers += 1;
                    if matches!(t.proto_kind.as_str(), "aave_v3" | "euler_v2") && acct.health_factor < 1.0 {
                        newly_seen_liq.push(((t.pool_addr, None, t.borrower_addr), sw.block_number));
                    }
                    let is_lower = sw
                        .lowest_hf
                        .as_ref()
                        .map(|(h, _)| acct.health_factor < *h)
                        .unwrap_or(true);
                    if is_lower {
                        let short_addr = if t.borrower_hex.len() >= 10 {
                            &t.borrower_hex[..10]
                        } else {
                            &t.borrower_hex
                        };
                        sw.lowest_hf = Some((
                            acct.health_factor,
                            format!(
                                "{} {} HF={:.4} debt=${:.0}",
                                t.proto_name,
                                short_addr,
                                acct.health_factor,
                                acct.total_debt_usd
                            ),
                        ));
                    }
                    if t.proto_kind == "aave_v3" && acct.health_factor < hot_watch_hf_threshold {
                        sw.new_hot_aave.push(HotAaveTarget {
                            proto_name: t.proto_name.clone(),
                            flashloan_fee_bps: t.flashloan_fee_bps,
                            pool_addr: t.pool_addr,
                            borrower_addr: t.borrower_addr,
                            borrower_hex: t.borrower_hex.clone(),
                            last_hf: acct.health_factor,
                            is_correlated: false,
                        });
                    } else if t.proto_kind == "euler_v2" && acct.health_factor < hot_watch_hf_threshold {
                        sw.new_hot_euler.push(HotEulerTarget {
                            proto_name: t.proto_name.clone(),
                            flashloan_fee_bps: t.flashloan_fee_bps,
                            vault_addr: t.pool_addr,
                            borrower_addr: t.borrower_addr,
                            borrower_hex: t.borrower_hex.clone(),
                        });
                    }
                    if let Some(cand) = evaluate_aave_borrower(
                        &t.proto_name,
                        &t.borrower_hex,
                        sw.block_number,
                        t.flashloan_fee_bps,
                        &acct,
                        &self.cfg,
                    ) {
                        if t.proto_kind == "aave_v3" && acct.health_factor < trigger_hf_threshold {
                            actionable.push(ActionableLiquidation::Aave {
                                protocol_name: t.proto_name.clone(),
                                pool_addr: t.pool_addr,
                                borrower: t.borrower_addr,
                                borrower_hex: t.borrower_hex.clone(),
                                collateral_usd: cand.collateral_usd,
                                debt_usd: cand.debt_usd,
                                health_factor: cand.health_factor,
                                close_factor: cand.close_factor,
                                est_net_profit_usd: cand.est_net_profit_usd,
                            });
                        } else if t.proto_kind == "euler_v2" && acct.health_factor < trigger_hf_threshold {
                            actionable.push(ActionableLiquidation::Euler {
                                protocol_name: t.proto_name.clone(),
                                vault_addr: t.pool_addr,
                                borrower: t.borrower_addr,
                                borrower_hex: t.borrower_hex.clone(),
                                collateral_usd: cand.collateral_usd,
                                debt_usd: cand.debt_usd,
                                health_factor: cand.health_factor,
                                est_net_profit_usd: cand.est_net_profit_usd,
                            });
                        }
                        sw.candidates.push(cand);
                    }
                } else if self.cfg.prune_zero_debt && acct.total_debt_usd < 1.0 {
                    sw.prune_entries
                        .push((t.proto_name.clone(), t.borrower_hex.clone()));
                }
            }
            for (k, blk) in newly_seen_liq {
                self.record_seen_liquidatable(k, blk);
            }
        }

        // 2. Step through Morpho Blue chunks
        while sw.aave_cursor >= sw.targets.len()
            && sw.morpho_cursor < sw.morpho_targets.len()
            && chunks_this_tick < eff_max_chunks
        {
            if chunks_this_tick > 0 && cold_chunk_delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(cold_chunk_delay_ms)).await;
            }
            let end = (sw.morpho_cursor + 100).min(sw.morpho_targets.len());
            let chunk = &sw.morpho_targets[sw.morpho_cursor..end];
            chunks_this_tick += 1;

            let mut calls = vec![call_l2_block_number(self.chain_id, self.mc3_addr, true)];
            let mut markets = Vec::new();
            let mut seen = HashSet::new();
            for t in chunk {
                if !seen.insert(t.market_id) {
                    continue;
                }
                if let Some(meta) = self.morpho_markets.get(&t.market_id) {
                    let is_routable = self.configured_tokens.contains(&meta.params.collateral_token)
                        && self.configured_tokens.contains(&meta.params.loan_token);
                    if is_routable {
                        markets.push(t.market_id);
                        calls.extend(market_calls(t.morpho_addr, &t.market_id, &meta.params));
                    }
                } else {
                    sw.failed_morpho_markets.insert(t.market_id);
                }
            }
            let positions_start = calls.len();
            calls.extend(chunk.iter().map(|t| Call3 {
                target: t.morpho_addr,
                allow_failure: true,
                call_data: encode_morpho_position(&t.market_id, &t.borrower_addr),
            }));
            sw.last_chunk_at = Some(Instant::now());
            let (results, _ms) = match rpc.multicall3_aggregate3(&calls).await {
                Ok(r) => {
                    sw.ok_chunks += 1;
                    sw.chunk_retries = 0;
                    sw.backoff_until = None;
                    sw.morpho_cursor = end;
                    r
                }
                Err(e) => {
                    sw.chunk_retries = sw.chunk_retries.saturating_add(1);
                    if sw.chunk_retries >= 4 {
                        warn!("morpho HF Multicall3 chunk skipped after 4 retries: {:#}", e);
                        sw.failed_chunks += 1;
                        sw.chunk_retries = 0;
                        sw.morpho_cursor = end;
                    } else {
                        let wait_ms = 1000u64 * (sw.chunk_retries as u64);
                        sw.backoff_until = Some(Instant::now() + Duration::from_millis(wait_ms));
                    }
                    self.cold_sweep = Some(sw);
                    return Ok(actionable);
                }
            };
            let block = read_u64_word(&results[0].return_data, 0).unwrap_or(sw.block_number);
            let mut live_mkts = HashMap::new();
            for (mid, raw) in markets.iter().zip(results[1..positions_start].chunks_exact(3)) {
                match AccruedMarket::decode(raw) {
                    Ok(snapshot) => {
                        sw.morpho_raw_markets.insert(*mid, *snapshot.market_raw());
                        live_mkts.insert(*mid, snapshot);
                    }
                    Err(e) => {
                        sw.failed_morpho_markets.insert(*mid);
                        warn!(block, market = %hex::encode(mid), "cold market skipped: {e}");
                    }
                }
            }
            let mut newly_seen_liq: Vec<(MonitorKey, u64)> = Vec::new();
            for (t, res) in chunk.iter().zip(&results[positions_start..]) {
                if !res.success || res.return_data.len() < 96 {
                    sw.failed_morpho_markets.insert(t.market_id);
                    continue;
                }
                let Ok(pos) = decode_morpho_position(&res.return_data) else {
                    continue;
                };
                if pos.borrow_shares <= 0.0 {
                    if self.cfg.prune_zero_debt {
                        sw.prune_entries.push((
                            t.proto_name.clone(),
                            format!("0x{}:{}", hex::encode(t.market_id), t.borrower_hex),
                        ));
                    }
                    continue;
                }
                if pos.collateral_raw == 0 {
                    continue;
                }
                let Some(meta) = self.morpho_markets.get(&t.market_id) else {
                    continue;
                };
                let is_routable = self.configured_tokens.contains(&meta.params.collateral_token)
                    && self.configured_tokens.contains(&meta.params.loan_token);
                let Some(market) = live_mkts.get(&t.market_id) else {
                    continue;
                };
                let Ok((borrowed_assets, coll_in_loan, hf)) = market.health(&pos, meta.params.lltv_raw) else {
                    sw.failed_morpho_markets.insert(t.market_id);
                    continue;
                };
                let loan_px_usd = Self::resolve_morpho_loan_usd_price(meta, usd_prices);
                if loan_px_usd <= 0.0 {
                    continue;
                }
                let scale = 10f64.powi(meta.loan_decimals as i32);
                let debt_usd = (borrowed_assets / scale) * loan_px_usd;
                let coll_usd = (coll_in_loan / scale) * loan_px_usd;
                if !is_routable || coll_usd < 50.0 {
                    continue;
                }

                if debt_usd >= self.cfg.min_debt_usd && hf.is_finite() {
                    sw.active_debt_borrowers += 1;
                    if hf < 1.0 {
                        newly_seen_liq.push(((t.morpho_addr, Some(t.market_id), t.borrower_addr), block));
                    }
                    let proto_label = format!(
                        "{}({}/{})",
                        t.proto_name, meta.coll_symbol, meta.loan_symbol
                    );
                    let is_lower = sw.lowest_hf.as_ref().map(|(h, _)| hf < *h).unwrap_or(true);
                    if is_lower {
                        let short_addr = if t.borrower_hex.len() >= 10 {
                            &t.borrower_hex[..10]
                        } else {
                            &t.borrower_hex
                        };
                        sw.lowest_hf = Some((
                            hf,
                            format!(
                                "{} {} HF={:.4} debt=${:.0}",
                                proto_label, short_addr, hf, debt_usd
                            ),
                        ));
                    }
                    if hf < hot_watch_hf_threshold {
                        sw.new_hot_morpho.push(HotMorphoTarget {
                            proto_name: t.proto_name.clone(),
                            flashloan_fee_bps: t.flashloan_fee_bps,
                            morpho_addr: t.morpho_addr,
                            market_id: t.market_id,
                            borrower_addr: t.borrower_addr,
                            borrower_hex: t.borrower_hex.clone(),
                        });
                    }
                    if let Some(cand) = evaluate_morpho_borrower(
                        &proto_label,
                        &t.borrower_hex,
                        block,
                        meta.lltv,
                        t.flashloan_fee_bps,
                        coll_usd,
                        debt_usd,
                        hf,
                        &self.cfg,
                    ) {
                        if hf < trigger_hf_threshold
                            && pos.borrow_shares_raw > 0
                            && pos.collateral_raw > 0
                        {
                            let coll_scale = 10f64.powi(meta.coll_decimals as i32);
                            actionable.push(ActionableLiquidation::Morpho {
                                protocol_label: proto_label.clone(),
                                morpho_addr: t.morpho_addr,
                                market_id: t.market_id,
                                market_params: meta.params,
                                borrower: t.borrower_addr,
                                borrower_hex: t.borrower_hex.clone(),
                                borrow_shares_raw: pos.borrow_shares_raw,
                                collateral_raw: pos.collateral_raw,
                                borrowed_assets_human: borrowed_assets / scale,
                                collateral_human: (pos.collateral_raw as f64) / coll_scale,
                                loan_symbol: meta.loan_symbol.clone(),
                                loan_decimals: meta.loan_decimals,
                                coll_symbol: meta.coll_symbol.clone(),
                                coll_decimals: meta.coll_decimals,
                                loan_px_usd,
                                debt_usd,
                                health_factor: hf,
                                est_net_profit_usd: cand.est_net_profit_usd,
                            });
                        }
                        sw.candidates.push(cand);
                    }
                }
            }
            for (k, blk) in newly_seen_liq {
                self.record_seen_liquidatable(k, blk);
            }
        }

        // 3. If chunks remain, save state back and yield to hot path!
        if sw.aave_cursor < sw.targets.len() || sw.morpho_cursor < sw.morpho_targets.len() {
            self.cold_sweep = Some(sw);
            return Ok(actionable);
        }

        // 4. Cold sweep finished: atomically prune zero-debt entries, swap hot lists & emit telemetry!
        self.last_hf_poll = Some(Instant::now());
        if !sw.prune_entries.is_empty() {
            let mut pruned = 0usize;
            for (pname, entry_key) in sw.prune_entries {
                if let Some(cur) = self.store.protocols.get_mut(&pname) {
                    if cur.borrowers.remove(&entry_key) {
                        pruned += 1;
                    }
                }
            }
            if pruned > 0 {
                let _ = self.save();
            }
        }

        let ready_count = sw
            .candidates
            .iter()
            .filter(|c| c.status == LiquidationStatus::Ready)
            .count();
        let watch_count = sw
            .candidates
            .iter()
            .filter(|c| c.status == LiquidationStatus::Watch)
            .count();

        // A single failed routable market must not prevent healthy markets from evicting repaid
        // or recovered hot targets. Retain previous hot entries ONLY for affected markets.
        if !sw.failed_morpho_markets.is_empty() || sw.failed_chunks > 0 {
            let mut seen: HashSet<_> = sw.new_hot_morpho.iter()
                .map(|t| (t.morpho_addr, t.market_id, t.borrower_addr)).collect();
            let keep_all = sw.failed_chunks > 0;
            sw.new_hot_morpho.extend(self.hot_morpho_targets.iter().filter(|t| {
                (keep_all || sw.failed_morpho_markets.contains(&t.market_id))
                    && seen.insert((t.morpho_addr, t.market_id, t.borrower_addr))
            }).cloned());
            warn!(
                failed_markets = sw.failed_morpho_markets.len(),
                failed_chunks = sw.failed_chunks,
                "incomplete sweep, retaining previous Morpho hot targets for affected markets only"
            );
        }
        let sweep_healthy = sw.ok_chunks > 0
            && (sw.failed_chunks == 0 || sw.ok_chunks >= sw.failed_chunks * 4);
        if sweep_healthy {
            let total_scanned = sw.targets.len() + sw.morpho_targets.len();
            let hot_total = sw.new_hot_aave.len() + sw.new_hot_morpho.len() + sw.new_hot_euler.len();
            info!(
                chain_id = self.chain_id,
                scanned = total_scanned,
                active_debt = sw.active_debt_borrowers,
                hot_targets = hot_total,
                hot_euler = sw.new_hot_euler.len(),
                watch = watch_count,
                ready = ready_count,
                ok_chunks = sw.ok_chunks,
                failed_chunks = sw.failed_chunks,
                elapsed_ms = sw.started_at.elapsed().as_millis() as u64,
                "[COLD_SWEEP_DONE] preemptive chunked sweep completed without blocking hot path"
            );
            self.last_stats = LendingStats {
                total_borrowers: total_scanned,
                active_debt_borrowers: sw.active_debt_borrowers,
                watch_count,
                ready_count,
                lowest_hf: sw.lowest_hf.as_ref().map(|(h, _)| *h),
                lowest_hf_desc: sw.lowest_hf.map(|(_, d)| d),
            };
            self.hot_aave_targets = sw.new_hot_aave;
            self.hot_morpho_targets = sw.new_hot_morpho;
            self.hot_euler_targets = sw.new_hot_euler;
            if !self.hot_aave_targets.is_empty() {
                self.classify_hot_aave_correlation(rpc, usd_prices).await;
            }
            if !sw.morpho_raw_markets.is_empty() && !self.hot_morpho_targets.is_empty() {
                self.refresh_morpho_borrow_rates(rpc, &sw.morpho_raw_markets).await;
            }
        } else {
            warn!(
                chain_id = self.chain_id,
                ok_chunks = sw.ok_chunks,
                failed_chunks = sw.failed_chunks,
                "[COLD_SWEEP_PARTIAL] preserving previous hot list due to incomplete reads"
            );
        }

        for cand in &sw.candidates {
            telemetry.record_liquidation_candidate(cand);
        }

        Ok(actionable)
    }

    /// Lightweight high-frequency Multicall3 check over ONLY the danger-zone hot watchlist
    /// (typically 5–30 borrowers with HF < 1.08), piggybacking getBlockNumber + getBasefee
    /// in the SAME single eth_call (26 CU total!).
    async fn poll_hot_watchlist(
        &mut self,
        rpc: &EvmRpcClient,
        critical_only: bool,
        block_number: u64,
        shock_triggered: bool,
        usd_prices: &HashMap<String, f64>,
        trigger_hf_threshold: f64,
        telemetry: &mut ShadowTelemetry,
    ) -> Result<(Vec<ActionableLiquidation>, Option<u64>, Option<u64>, f64)> {
        let mut actionable = Vec::new();
        let mut calls: Vec<Call3> = Vec::new();

        let aave: Vec<_> = self.hot_aave_targets.iter().filter(|t| {
            !critical_only || self.critical.contains(&(t.pool_addr, None, t.borrower_addr))
        }).collect();
        let euler: Vec<_> = self.hot_euler_targets.iter().filter(|t| {
            !critical_only || self.critical.contains(&(t.vault_addr, None, t.borrower_addr))
        }).collect();
        let morpho: Vec<_> = self.hot_morpho_targets.iter().filter(|t| {
            let k = (t.morpho_addr, Some(t.market_id), t.borrower_addr);
            !critical_only || self.critical.contains(&k) || self.eta_crossings.contains_key(&k)
        }).collect();
        let mut next_critical = HashSet::new();
        let poll_now = Instant::now();
        let mut min_eta_secs = f64::INFINITY;

        // Collect unique Morpho markets referenced by hot watchlist
        let mut hot_mkts: Vec<([u8; 20], [u8; 32])> = Vec::new();
        let mut seen_mkts: HashSet<[u8; 32]> = HashSet::new();
        for mt in &morpho {
            if self.morpho_markets.contains_key(&mt.market_id) && seen_mkts.insert(mt.market_id) {
                hot_mkts.push((mt.morpho_addr, mt.market_id));
            }
        }

        // Prepend 0: canonical L2 blockNumber (ArbSys on Arbitrum), 1: getBasefee() in the exact same eth_call!
        calls.push(call_l2_block_number(self.chain_id, self.mc3_addr, true));
        calls.push(Call3 {
            target: self.mc3_addr,
            allow_failure: true,
            call_data: SEL_GET_BASEFEE.to_vec(),
        });

        // Pack: [Aave getUserAccountData...] + [Euler accountLiquidity...] + [Morpho market() + oracle.price()...] + [Morpho position()...]
        let aave_start = calls.len();
        let aave_len = aave.len();
        let euler_len = euler.len();
        let morpho_len = morpho.len();
        for t in &aave {
            calls.push(Call3 {
                target: t.pool_addr,
                allow_failure: true,
                call_data: encode_get_user_account_data(&t.borrower_addr),
            });
        }
        let euler_start = calls.len();
        for t in &euler {
            calls.push(Call3 {
                target: t.vault_addr,
                allow_failure: true,
                call_data: encode_euler_account_liquidity(&t.borrower_addr, true),
            });
        }
        let mkt_start = calls.len();
        for (morpho_addr, mid) in &hot_mkts {
            let meta = &self.morpho_markets[mid];
            calls.extend(market_calls(*morpho_addr, mid, &meta.params));
        }
        let pos_start = calls.len();
        for mt in &morpho {
            calls.push(Call3 {
                target: mt.morpho_addr,
                allow_failure: true,
                call_data: encode_morpho_position(&mt.market_id, &mt.borrower_addr),
            });
        }
        if calls.len() <= 2 {
            self.critical.clear();
            return Ok((actionable, None, None, 0.0));
        }

        let (results, rpc_ms) = rpc.multicall3_aggregate3(&calls).await?;
        let live_blk = if results[0].success && results[0].return_data.len() >= 32 {
            read_u64_word(&results[0].return_data, 0).ok()
        } else {
            None
        };
        let live_bf = if results[1].success && results[1].return_data.len() >= 32 {
            read_u64_word(&results[1].return_data, 0).ok()
        } else {
            None
        };
        let eff_blk = live_blk.unwrap_or(block_number);
        let mut min_hot_hf = f64::INFINITY;
        let mut min_hot_desc = String::new();

        // 1. Decode hot Aave targets
        let mut newly_seen_liq: Vec<(MonitorKey, u64)> = Vec::new();
        for (i, t) in aave.iter().enumerate() {
            let res = &results[aave_start + i];
            if !res.success || res.return_data.len() < 192 {
                continue;
            }
            let Ok(acct) = decode_aave_user_account_data(&res.return_data) else {
                continue;
            };
            if acct.total_debt_usd >= self.cfg.min_debt_usd && acct.health_factor.is_finite() {
                if acct.health_factor < min_hot_hf {
                    min_hot_hf = acct.health_factor;
                    let short_b = &t.borrower_hex[..t.borrower_hex.len().min(10)];
                    min_hot_desc = format!("{} {} debt=${:.0}", t.proto_name, short_b, acct.total_debt_usd);
                }
                if volatile_critical_hf(acct.health_factor, t.is_correlated) {
                    next_critical.insert((t.pool_addr, None, t.borrower_addr));
                }
                if acct.health_factor < 1.0 {
                    newly_seen_liq.push(((t.pool_addr, None, t.borrower_addr), eff_blk));
                }
                if acct.health_factor < trigger_hf_threshold && (!critical_only || acct.health_factor < 1.0) {
                    if let Some(cand) = evaluate_aave_borrower(
                        &t.proto_name,
                        &t.borrower_hex,
                        eff_blk,
                        t.flashloan_fee_bps,
                        &acct,
                        &self.cfg,
                    ) {
                        telemetry.record_liquidation_candidate(&cand);
                        actionable.push(ActionableLiquidation::Aave {
                            protocol_name: t.proto_name.clone(),
                            pool_addr: t.pool_addr,
                            borrower: t.borrower_addr,
                            borrower_hex: t.borrower_hex.clone(),
                            collateral_usd: cand.collateral_usd,
                            debt_usd: cand.debt_usd,
                            health_factor: cand.health_factor,
                            close_factor: cand.close_factor,
                            est_net_profit_usd: cand.est_net_profit_usd,
                        });
                    }
                }
            }
        }

        // 1b. Decode hot Euler V2 (HypurrFi) targets
        for (i, t) in euler.iter().enumerate() {
            let res = &results[euler_start + i];
            if !res.success || res.return_data.len() < 64 {
                continue;
            }
            let Ok(acct) = decode_euler_account_liquidity(&res.return_data) else {
                continue;
            };
            if acct.total_debt_usd >= self.cfg.min_debt_usd && acct.health_factor.is_finite() {
                if acct.health_factor < min_hot_hf {
                    min_hot_hf = acct.health_factor;
                    let short_b = &t.borrower_hex[..t.borrower_hex.len().min(10)];
                    min_hot_desc = format!("{} {} debt=${:.0}", t.proto_name, short_b, acct.total_debt_usd);
                }
                if volatile_critical_hf(acct.health_factor, false) {
                    next_critical.insert((t.vault_addr, None, t.borrower_addr));
                }
                if acct.health_factor < 1.0 {
                    newly_seen_liq.push(((t.vault_addr, None, t.borrower_addr), eff_blk));
                }
                if acct.health_factor < trigger_hf_threshold && (!critical_only || acct.health_factor < 1.0) {
                    if let Some(cand) = evaluate_aave_borrower(
                        &t.proto_name,
                        &t.borrower_hex,
                        eff_blk,
                        t.flashloan_fee_bps,
                        &acct,
                        &self.cfg,
                    ) {
                        telemetry.record_liquidation_candidate(&cand);
                        actionable.push(ActionableLiquidation::Euler {
                            protocol_name: t.proto_name.clone(),
                            vault_addr: t.vault_addr,
                            borrower: t.borrower_addr,
                            borrower_hex: t.borrower_hex.clone(),
                            collateral_usd: cand.collateral_usd,
                            debt_usd: cand.debt_usd,
                            health_factor: cand.health_factor,
                            est_net_profit_usd: cand.est_net_profit_usd,
                        });
                    }
                }
            }
        }

        // Each market was accrued ephemerally in this same eth_call.
        let mut live_mkts = HashMap::new();
        for ((_, mid), raw) in hot_mkts.iter().zip(results[mkt_start..pos_start].chunks_exact(3)) {
            match AccruedMarket::decode(raw) {
                Ok(snapshot) => { live_mkts.insert(*mid, snapshot); }
                Err(e) => warn!(block = eff_blk, market = %hex::encode(mid), "hot market skipped: {e}"),
            }
        }

        // 3. Decode hot Morpho positions
        for (i, mt) in morpho.iter().enumerate() {
            let res = &results[pos_start + i];
            if !res.success || res.return_data.len() < 96 {
                continue;
            }
            let Ok(pos) = decode_morpho_position(&res.return_data) else {
                continue;
            };
            if pos.borrow_shares_raw == 0 || pos.collateral_raw == 0 {
                continue;
            }
            let Some(meta) = self.morpho_markets.get(&mt.market_id) else {
                continue;
            };
            let Some(market) = live_mkts.get(&mt.market_id) else {
                continue;
            };
            let Ok((borrowed_assets, coll_in_loan, hf)) = market.health(&pos, meta.params.lltv_raw) else {
                warn!(block = eff_blk, market = %hex::encode(mt.market_id), "invalid Morpho position");
                continue;
            };
            let loan_px_usd = Self::resolve_morpho_loan_usd_price(meta, usd_prices);
            if loan_px_usd <= 0.0 {
                continue;
            }
            let scale = 10f64.powi(meta.loan_decimals as i32);
            let debt_usd = (borrowed_assets / scale) * loan_px_usd;
            let coll_usd = (coll_in_loan / scale) * loan_px_usd;
            if debt_usd < self.cfg.min_debt_usd {
                continue;
            }
            let proto_label = format!("{}({}/{})", mt.proto_name, meta.coll_symbol, meta.loan_symbol);
            if hf < min_hot_hf {
                min_hot_hf = hf;
                let short_b = &mt.borrower_hex[..mt.borrower_hex.len().min(10)];
                min_hot_desc = format!("{} {} debt=${:.0}", proto_label, short_b, debt_usd);
            }
            let mkey = (mt.morpho_addr, Some(mt.market_id), mt.borrower_addr);
            let correlated = is_correlated_pair(&meta.coll_symbol, &meta.loan_symbol);
            if volatile_critical_hf(hf, correlated) {
                next_critical.insert(mkey);
            }
            // Proactive interest-accrual ETA tracking: promote positions expected to cross
            // HF < 1.0 via pure interest within 180s (even for correlated pairs > 1.00005).
            if hf >= 1.0 {
                if let Some(&rate_per_sec) = self.morpho_borrow_rates.get(&mt.market_id) {
                    if let Some(eta_s) = eta_to_liquidation_secs(hf, rate_per_sec) {
                        if eta_s < min_eta_secs {
                            min_eta_secs = eta_s;
                        }
                        if eta_s <= 300.0 {
                            self.eta_crossings
                                .insert(mkey, poll_now + Duration::from_secs_f64(eta_s));
                        } else {
                            self.eta_crossings.remove(&mkey);
                        }
                        if eta_s <= 180.0 {
                            next_critical.insert(mkey);
                        }
                    }
                }
            } else {
                self.eta_crossings.remove(&mkey);
                newly_seen_liq.push((mkey, eff_blk));
            }
            if hf >= trigger_hf_threshold || (critical_only && hf >= 1.0) {
                continue;
            }
            if let Some(cand) = evaluate_morpho_borrower(
                &proto_label,
                &mt.borrower_hex,
                eff_blk,
                meta.lltv,
                mt.flashloan_fee_bps,
                coll_usd,
                debt_usd,
                hf,
                &self.cfg,
            ) {
                telemetry.record_liquidation_candidate(&cand);
                let coll_scale = 10f64.powi(meta.coll_decimals as i32);
                actionable.push(ActionableLiquidation::Morpho {
                    protocol_label: proto_label,
                    morpho_addr: mt.morpho_addr,
                    market_id: mt.market_id,
                    market_params: meta.params,
                    borrower: mt.borrower_addr,
                    borrower_hex: mt.borrower_hex.clone(),
                    borrow_shares_raw: pos.borrow_shares_raw,
                    collateral_raw: pos.collateral_raw,
                    borrowed_assets_human: borrowed_assets / scale,
                    collateral_human: (pos.collateral_raw as f64) / coll_scale,
                    loan_symbol: meta.loan_symbol.clone(),
                    loan_decimals: meta.loan_decimals,
                    coll_symbol: meta.coll_symbol.clone(),
                    coll_decimals: meta.coll_decimals,
                    loan_px_usd,
                    debt_usd,
                    health_factor: hf,
                    est_net_profit_usd: cand.est_net_profit_usd,
                });
            }
        }

        for (k, blk) in newly_seen_liq {
            self.record_seen_liquidatable(k, blk);
        }
        if next_critical != self.critical || (critical_only && !actionable.is_empty()) {
            let eta_str = if min_eta_secs.is_finite() {
                format!("{:.1}s", min_eta_secs)
            } else {
                "n/a".to_string()
            };
            info!(block = eff_blk, targets = next_critical.len(), critical_only,
                min_hf = %min_hot_hf, min_eta = %eta_str, eta_tracked = self.eta_crossings.len(),
                actionable = actionable.len(), "[CRITICAL_HF] monitoring transition");
        }
        self.critical = next_critical;
        // Record exact block & latency on shock-triggered hot reads or periodic critical-HF snapshots
        let crit_due = shock_triggered
            || (min_hot_hf < 1.03
                && self
                    .last_critical_log
                    .map(|t| t.elapsed() >= Duration::from_secs(60))
                    .unwrap_or(true));
        if crit_due && min_hot_hf.is_finite() {
            self.last_critical_log = Some(Instant::now());
            info!(
                chain_id = self.chain_id,
                block = eff_blk,
                shock = shock_triggered,
                rpc_ms = format!("{:.1}", rpc_ms),
                hot_aave = aave_len,
                hot_euler = euler_len,
                hot_morpho = morpho_len,
                min_hf = format!("{:.5}", min_hot_hf),
                target = %min_hot_desc,
                actionable = actionable.len(),
                "[HOT_POLL_TRACE] critical hot-list block read"
            );
        }

        Ok((actionable, live_blk, live_bf, rpc_ms))
    }
}

#[cfg(test)]
mod critical_tests {
    #[test]
    fn only_pre_crossing_positions_need_extra_reads() {
        use super::{critical_hf, is_correlated_pair, volatile_critical_hf};
        assert!(critical_hf(1.000004));
        assert!(critical_hf(1.0));
        assert!(!critical_hf(1.00045));
        assert!(!critical_hf(0.9999));
        assert!(!critical_hf(f64::NAN));

        // Correlated pairs (USDe/USDC, cbETH/WETH) stay tight at 1.0..=1.00005
        assert!(is_correlated_pair("USDe", "USDC"));
        assert!(is_correlated_pair("cbETH", "WETH"));
        assert!(!is_correlated_pair("cbBTC", "USDC"));
        assert!(!volatile_critical_hf(1.0049, true));
        assert!(volatile_critical_hf(1.00003, true));

        // Volatile pairs (cbBTC/USDC, WETH/USDC, Aave) widen to 1.0..=1.006
        assert!(volatile_critical_hf(1.0049, false));
        assert!(volatile_critical_hf(1.006, false));
        assert!(!volatile_critical_hf(1.0061, false));
        assert!(!volatile_critical_hf(0.999, false));
    }

    #[test]
    fn has_hot_target_filters_irrelevant_shocks() {
        use super::{HotAaveTarget, HotMorphoTarget, LendingScanner, MorphoMarketMeta};
        use mev_core::abi::DecodedMorphoMarketParams;
        use mev_core::config::ShadowConfig;

        let cfg = ShadowConfig::load(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/base.toml"),
        )
        .unwrap();
        let cbbtc = "0xcbb7c0000ab88b473b1f5afd9ef808440eed33bf";
        let usdc = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
        let mut scanner = LendingScanner::load(
            8453,
            &cfg.lending,
            &cfg.tokens,
            "/tmp/nonexistent_mev_test_borrowers.json",
            "0xcA11bde05977b3631167028862bE2a173976CA11",
        )
        .unwrap();

        let mid = [0x11u8; 32];
        let morpho = [0x22u8; 20];
        let bor = [0x33u8; 20];
        let cbbtc_addr = mev_core::abi::parse_address(cbbtc).unwrap();
        let usdc_addr = mev_core::abi::parse_address(usdc).unwrap();
        scanner.morpho_markets.insert(
            mid,
            MorphoMarketMeta {
                params: DecodedMorphoMarketParams {
                    loan_token: usdc_addr,
                    collateral_token: cbbtc_addr,
                    oracle: [0u8; 20],
                    irm: [0u8; 20],
                    lltv_raw: 860_000_000_000_000_000,
                    lltv: 0.86,
                },
                loan_symbol: "USDC".into(),
                loan_decimals: 6,
                loan_is_stable: true,
                coll_symbol: "cbBTC".into(),
                coll_decimals: 8,
                lltv: 0.86,
            },
        );
        scanner.hot_morpho_targets.push(HotMorphoTarget {
            proto_name: "MorphoBase".into(),
            flashloan_fee_bps: 0.0,
            morpho_addr: morpho,
            market_id: mid,
            borrower_addr: bor,
            borrower_hex: "0x3333333333333333333333333333333333333333".into(),
        });

        // Noisy altcoin shocks with zero hot targets must be ignored!
        assert!(!scanner.has_hot_target_for_assets(&["VVV".into(), "ZEC".into()]));
        assert!(!scanner.has_hot_target_for_assets(&["ETH".into()]));
        // BTC shock matches cbBTC/USDC hot market!
        assert!(scanner.has_hot_target_for_assets(&["BTC".into()]));
        assert!(scanner.has_hot_target_for_assets(&["VVV".into(), "BTC".into()]));

        // With an Aave hot target, ETH/BTC trigger while VVV still does not
        scanner.hot_aave_targets.push(HotAaveTarget {
            proto_name: "AaveV3Base".into(),
            flashloan_fee_bps: 5.0,
            pool_addr: [0x44u8; 20],
            borrower_addr: bor,
            borrower_hex: "0x3333333333333333333333333333333333333333".into(),
            last_hf: 1.02,
            is_correlated: false,
        });
        assert!(scanner.has_hot_target_for_assets(&["ETH".into()]));
        assert!(!scanner.has_hot_target_for_assets(&["VVV".into()]));
    }

    #[test]
    fn reconcile_classification_excludes_unroutable_markets_from_missed_in_scope() {
        use super::classify_external_liquidation;
        // Unconfigured collateral (e.g. Felix hwHLP/USDT0) must be `unroutable_market`, NOT `missed_in_scope`
        assert_eq!(
            classify_external_liquidation(false, true, false, 772.14, 100.0, 57.23, true),
            "unroutable_market"
        );
        // Non-allowlisted takes precedence over unroutable
        assert_eq!(
            classify_external_liquidation(false, false, false, 772.14, 100.0, 57.23, true),
            "not_in_allowlist"
        );
        // Routable + indexed + above threshold -> real `missed_in_scope`
        assert_eq!(
            classify_external_liquidation(false, true, true, 772.14, 100.0, 57.23, true),
            "missed_in_scope"
        );
        // Our own execution always wins
        assert_eq!(
            classify_external_liquidation(true, true, false, 772.14, 100.0, 57.23, true),
            "ours_executed"
        );
        // Dust sweeps ($0.51 / $0.0002) with bonus < $2.0 are below_min_profit, NOT small_repayment
        assert_eq!(
            classify_external_liquidation(false, true, true, 0.51, 200.0, 0.02, true),
            "below_min_profit"
        );
        // Partial repayment below min_debt_usd but with >= $2 bonus stays small_repayment (needs_review)
        assert_eq!(
            classify_external_liquidation(false, true, true, 69.0, 200.0, 8.75, true),
            "small_repayment"
        );
    }
}
