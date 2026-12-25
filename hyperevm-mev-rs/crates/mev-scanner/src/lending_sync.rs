use anyhow::{Context, Result};
use mev_core::abi::{
    decode_aave_user_account_data, decode_erc20_decimals, decode_erc20_symbol,
    decode_euler_account_liquidity, decode_morpho_market, decode_morpho_market_params,
    decode_morpho_oracle_price, decode_morpho_position, encode_euler_account_liquidity,
    encode_get_user_account_data, encode_morpho_id_to_market_params, encode_morpho_market,
    encode_morpho_position, parse_address, parse_bytes32, read_u64_word, Call3,
    DecodedMorphoMarketParams, SEL_ERC20_DECIMALS, SEL_ERC20_SYMBOL, SEL_GET_BASEFEE,
    SEL_GET_BLOCK_NUMBER, SEL_MORPHO_ORACLE_PRICE, TOPIC_AAVE_V3_BORROW, TOPIC_AAVE_V3_REPAY,
    TOPIC_AAVE_V3_SUPPLY, TOPIC_AAVE_V3_WITHDRAW, TOPIC_EULER_V2_BORROW, TOPIC_EULER_V2_REPAY,
    TOPIC_MORPHO_BORROW, TOPIC_MORPHO_REPAY,
};
use mev_core::config::{LendingConfig, LendingProtocolConfig, TokenConfig};
use mev_core::lending::{
    evaluate_aave_borrower, evaluate_morpho_borrower, LiquidationCandidate, LiquidationStatus,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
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
}

#[derive(Debug, Clone)]
struct MorphoMarketMeta {
    pub params: DecodedMorphoMarketParams,
    pub loan_symbol: String,
    pub loan_decimals: u8,
    pub loan_is_stable: bool,
    pub coll_symbol: String,
    pub coll_decimals: u8,
    pub oracle: [u8; 20],
    pub lltv: f64,
}

#[derive(Debug, Clone)]
struct HotAaveTarget {
    proto_name: String,
    flashloan_fee_bps: f64,
    pool_addr: [u8; 20],
    borrower_addr: [u8; 20],
    borrower_hex: String,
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

pub struct LendingTickOutcome {
    pub actionable: Vec<ActionableLiquidation>,
    pub hot_block_number: Option<u64>,
    pub hot_basefee_wei: Option<u64>,
    pub hot_rpc_ms: Option<f64>,
}

pub struct LendingScanner {
    chain_id: u64,
    cfg: LendingConfig,
    mc3_addr: [u8; 20],
    store_path: PathBuf,
    store: BorrowerStoreFile,
    token_meta: HashMap<[u8; 20], (String, u8, bool)>,
    configured_tokens: HashSet<[u8; 20]>,
    morpho_markets: HashMap<[u8; 32], MorphoMarketMeta>,
    hot_aave_targets: Vec<HotAaveTarget>,
    hot_morpho_targets: Vec<HotMorphoTarget>,
    gql_http: reqwest::Client,
    last_gql_sync: Option<Instant>,
    last_logs_poll: Option<Instant>,
    last_hf_poll: Option<Instant>,
    last_hot_poll: Option<Instant>,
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
        let mut configured_tokens = HashSet::new();
        for t in tokens {
            if let Ok(addr) = parse_address(&t.address) {
                token_meta.insert(addr, (t.symbol.clone(), t.decimals, t.is_stable));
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
        Ok(Self {
            chain_id,
            cfg: cfg.clone(),
            mc3_addr,
            store_path: path,
            store,
            token_meta,
            configured_tokens,
            morpho_markets: HashMap::new(),
            hot_aave_targets: Vec::new(),
            hot_morpho_targets: Vec::new(),
            gql_http,
            last_gql_sync: None,
            last_logs_poll: None,
            last_hf_poll: None,
            last_hot_poll: None,
            harvest_group_cursor: 0,
            last_stats: LendingStats {
                total_borrowers: existing_count,
                ..Default::default()
            },
        })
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

    #[allow(clippy::too_many_arguments)]
    pub async fn tick(
        &mut self,
        hot_rpc: &EvmRpcClient,
        cold_rpc: &EvmRpcClient,
        latest_block: u64,
        shock_triggered: bool,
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
        };

        // 1. Hot-watchlist fast path FIRST on price shock (1 single Alchemy eth_call in 14-31ms!)
        let has_hot = !self.hot_aave_targets.is_empty() || !self.hot_morpho_targets.is_empty();
        let hot_due = (shock_triggered && has_hot)
            || (hot_poll_interval_secs > 0
                && has_hot
                && self
                    .last_hot_poll
                    .map(|t| t.elapsed() >= Duration::from_secs(hot_poll_interval_secs))
                    .unwrap_or(true));
        if hot_due {
            self.last_hot_poll = Some(Instant::now());
            let (act, blk_opt, bf_opt, ms) = self
                .poll_hot_watchlist(
                    hot_rpc,
                    latest_block,
                    usd_prices,
                    trigger_hf_threshold,
                    telemetry,
                )
                .await?;
            outcome.hot_block_number = blk_opt;
            outcome.hot_basefee_wei = bf_opt;
            outcome.hot_rpc_ms = Some(ms);
            if !act.is_empty() {
                outcome.actionable = act;
                return Ok(outcome);
            }
            if shock_triggered {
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
        if self.cfg.morpho_gql_interval_secs > 0 {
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

        // 3. Full batched Multicall3 HF monitor on FREE cold_rpc (periodic, or initial boot if hot empty)
        let hf_due = (shock_triggered && !has_hot)
            || self
                .last_hf_poll
                .map(|t| t.elapsed() >= Duration::from_secs(self.cfg.hf_poll_interval_secs))
                .unwrap_or(true);
        if hf_due {
            self.last_hf_poll = Some(Instant::now());
            self.last_hot_poll = Some(Instant::now());
            outcome.actionable = self
                .refresh_health_factors(
                    cold_rpc,
                    eff_block,
                    usd_prices,
                    trigger_hf_threshold,
                    hot_watch_hf_threshold,
                    cold_chunk_delay_ms,
                    telemetry,
                )
                .await?;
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
                             where: { chainId_in: [$chainId], marketUniqueKey_in: $markets, borrowShares_gte: 1, healthFactor_lte: 1.35 }) { \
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
                             where: { chainId_in: [$chainId], borrowShares_gte: 1, healthFactor_lte: 1.35 }) { \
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

    async fn ensure_morpho_markets_loaded(
        &mut self,
        rpc: &EvmRpcClient,
        morpho_addr: [u8; 20],
        market_ids: &[[u8; 32]],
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
            let Ok((results, _)) = rpc.multicall3_aggregate3(&calls).await else {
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
            if let Ok((results, _)) = rpc.multicall3_aggregate3(&calls).await {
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
                    oracle: mp.oracle,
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

    fn resolve_morpho_loan_usd_price(
        meta: &MorphoMarketMeta,
        usd_prices: &HashMap<String, f64>,
    ) -> f64 {
        if meta.loan_is_stable {
            return 1.0;
        }
        if let Some(&px) = usd_prices.get(&meta.loan_symbol) {
            if px > 0.0 && px.is_finite() {
                return px;
            }
        }
        let u = meta.loan_symbol.to_uppercase();
        if u.contains("USD") || u.contains("DAI") {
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
        0.0
    }

    #[allow(clippy::too_many_arguments)]
    async fn refresh_health_factors(
        &mut self,
        rpc: &EvmRpcClient,
        block_number: u64,
        usd_prices: &HashMap<String, f64>,
        trigger_hf_threshold: f64,
        hot_watch_hf_threshold: f64,
        cold_chunk_delay_ms: u64,
        telemetry: &mut ShadowTelemetry,
    ) -> Result<Vec<ActionableLiquidation>> {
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
            return Ok(Vec::new());
        }

        let mut active_debt_borrowers = 0usize;
        let mut candidates: Vec<LiquidationCandidate> = Vec::new();
        let mut actionable: Vec<ActionableLiquidation> = Vec::new();
        let mut new_hot_aave: Vec<HotAaveTarget> = Vec::new();
        let mut new_hot_morpho: Vec<HotMorphoTarget> = Vec::new();
        let mut lowest_hf: Option<(f64, String)> = None;
        let mut prune_entries: Vec<(String, String)> = Vec::new();

        // 1. Poll Aave V3 + Euler V2 accounts (chunks of 100 per Multicall3)
        let mut ok_chunks = 0usize;
        for (c_idx, chunk) in targets.chunks(100).enumerate() {
            if c_idx > 0 && cold_chunk_delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(cold_chunk_delay_ms)).await;
            }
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

            let (results, _ms) = match rpc.multicall3_aggregate3(&calls).await {
                Ok(r) => {
                    ok_chunks += 1;
                    r
                }
                Err(e) => {
                    warn!("lending HF Multicall3 chunk failed: {:#}", e);
                    continue;
                }
            };

            for (t, res) in chunk.iter().zip(results.iter()) {
                if !res.success {
                    // For Euler V2, repaid / zero-debt accounts revert with E_NoLiability()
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
                    active_debt_borrowers += 1;
                    let is_lower = lowest_hf
                        .as_ref()
                        .map(|(h, _)| acct.health_factor < *h)
                        .unwrap_or(true);
                    if is_lower {
                        let short_addr = if t.borrower_hex.len() >= 10 {
                            &t.borrower_hex[..10]
                        } else {
                            &t.borrower_hex
                        };
                        lowest_hf = Some((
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
                        new_hot_aave.push(HotAaveTarget {
                            proto_name: t.proto_name.clone(),
                            flashloan_fee_bps: t.flashloan_fee_bps,
                            pool_addr: t.pool_addr,
                            borrower_addr: t.borrower_addr,
                            borrower_hex: t.borrower_hex.clone(),
                        });
                    }
                    if let Some(cand) = evaluate_aave_borrower(
                        &t.proto_name,
                        &t.borrower_hex,
                        block_number,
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
                        }
                        candidates.push(cand);
                    }
                } else if self.cfg.prune_zero_debt && acct.total_debt_usd < 1.0 {
                    prune_entries.push((t.proto_name.clone(), t.borrower_hex.clone()));
                }
            }
        }

        // 2. Poll Morpho Blue (Felix) markets + positions
        if !morpho_targets.is_empty() {
            // 2a. Lazily load static market params (loanToken, collateralToken, oracle, lltv)
            for (&morpho_addr, mids_set) in &morpho_markets_by_pool {
                let mids: Vec<[u8; 32]> = mids_set.iter().copied().collect();
                self.ensure_morpho_markets_loaded(rpc, morpho_addr, &mids)
                    .await;
            }

            // 2b. Refresh live market(id) + oracle.price() for all discovered markets in 1-2 Multicall3 calls
            let mut live_mkts: HashMap<[u8; 32], (f64, f64, f64)> = HashMap::new();
            for (&morpho_addr, mids_set) in &morpho_markets_by_pool {
                let known_mids: Vec<[u8; 32]> = mids_set
                    .iter()
                    .copied()
                    .filter(|m| self.morpho_markets.contains_key(m))
                    .collect();
                for chunk in known_mids.chunks(45) {
                    let mut calls = Vec::with_capacity(chunk.len() * 2);
                    for mid in chunk {
                        let meta = &self.morpho_markets[mid];
                        calls.push(Call3 {
                            target: morpho_addr,
                            allow_failure: true,
                            call_data: encode_morpho_market(mid),
                        });
                        calls.push(Call3 {
                            target: meta.oracle,
                            allow_failure: true,
                            call_data: SEL_MORPHO_ORACLE_PRICE.to_vec(),
                        });
                    }
                    let Ok((results, _)) = rpc.multicall3_aggregate3(&calls).await else {
                        continue;
                    };
                    for (i, mid) in chunk.iter().enumerate() {
                        let mk_res = &results[i * 2];
                        let px_res = &results[i * 2 + 1];
                        if !mk_res.success || !px_res.success {
                            continue;
                        }
                        if let (Ok(mk), Ok(ora_px)) = (
                            decode_morpho_market(&mk_res.return_data),
                            decode_morpho_oracle_price(&px_res.return_data),
                        ) {
                            if mk.total_borrow_shares > 0.0
                                && mk.total_borrow_assets > 0.0
                                && ora_px > 0.0
                            {
                                live_mkts.insert(
                                    *mid,
                                    (mk.total_borrow_assets, mk.total_borrow_shares, ora_px),
                                );
                            }
                        }
                    }
                }
            }

            // 2c. Poll position(market_id, borrower) in chunks of 100
            for (c_idx, chunk) in morpho_targets.chunks(100).enumerate() {
                if (c_idx > 0 || !targets.is_empty()) && cold_chunk_delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(cold_chunk_delay_ms)).await;
                }
                let calls: Vec<Call3> = chunk
                    .iter()
                    .map(|t| Call3 {
                        target: t.morpho_addr,
                        allow_failure: true,
                        call_data: encode_morpho_position(&t.market_id, &t.borrower_addr),
                    })
                    .collect();
                let (results, _ms) = match rpc.multicall3_aggregate3(&calls).await {
                    Ok(r) => {
                        ok_chunks += 1;
                        r
                    }
                    Err(e) => {
                        warn!("morpho HF Multicall3 chunk failed: {:#}", e);
                        continue;
                    }
                };
                for (t, res) in chunk.iter().zip(results.iter()) {
                    if !res.success || res.return_data.len() < 96 {
                        continue;
                    }
                    let Ok(pos) = decode_morpho_position(&res.return_data) else {
                        continue;
                    };
                    if pos.borrow_shares <= 0.0 {
                        if self.cfg.prune_zero_debt {
                            prune_entries.push((
                                t.proto_name.clone(),
                                format!("0x{}:{}", hex::encode(t.market_id), t.borrower_hex),
                            ));
                        }
                        continue;
                    }
                    // Skip uncollateralized / zero-collateral bad-debt markets (HF=0, nothing seizable!)
                    if pos.collateral_raw == 0 {
                        continue;
                    }
                    let Some(meta) = self.morpho_markets.get(&t.market_id) else {
                        continue;
                    };
                    let is_routable = self.configured_tokens.contains(&meta.params.collateral_token)
                        && self.configured_tokens.contains(&meta.params.loan_token);
                    let Some(&(tot_bor_assets, tot_bor_shares, ora_px)) =
                        live_mkts.get(&t.market_id)
                    else {
                        continue;
                    };
                    let borrowed_assets = (pos.borrow_shares / tot_bor_shares) * tot_bor_assets;
                    if borrowed_assets <= 0.0 {
                        continue;
                    }
                    let coll_in_loan = (pos.collateral * ora_px) / 1e36;
                    let hf = (coll_in_loan * meta.lltv) / borrowed_assets;
                    let loan_px_usd = Self::resolve_morpho_loan_usd_price(meta, usd_prices);
                    if loan_px_usd <= 0.0 {
                        continue;
                    }
                    let scale = 10f64.powi(meta.loan_decimals as i32);
                    let debt_usd = (borrowed_assets / scale) * loan_px_usd;
                    let coll_usd = (coll_in_loan / scale) * loan_px_usd;
                    // Ignore unroutable insolvent/bad-debt markets (e.g. AVLT or expired Pendle PT tokens)
                    // so they never pollute hot-list, trigger wasted Alchemy pool syncs, or spam [LIQ_NO_ROUTE]!
                    if !is_routable || coll_usd < 50.0 {
                        continue;
                    }

                    if debt_usd >= self.cfg.min_debt_usd && hf.is_finite() {
                        active_debt_borrowers += 1;
                        let proto_label = format!(
                            "{}({}/{})",
                            t.proto_name, meta.coll_symbol, meta.loan_symbol
                        );
                        let is_lower = lowest_hf.as_ref().map(|(h, _)| hf < *h).unwrap_or(true);
                        if is_lower {
                            let short_addr = if t.borrower_hex.len() >= 10 {
                                &t.borrower_hex[..10]
                            } else {
                                &t.borrower_hex
                            };
                            lowest_hf = Some((
                                hf,
                                format!(
                                    "{} {} HF={:.4} debt=${:.0}",
                                    proto_label, short_addr, hf, debt_usd
                                ),
                            ));
                        }
                        if hf < hot_watch_hf_threshold {
                            new_hot_morpho.push(HotMorphoTarget {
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
                            block_number,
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
                            candidates.push(cand);
                        }
                    }
                }
            }
        }

        if !prune_entries.is_empty() {
            let mut pruned = 0usize;
            for (pname, entry_key) in prune_entries {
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

        let ready_count = candidates
            .iter()
            .filter(|c| c.status == LiquidationStatus::Ready)
            .count();
        let watch_count = candidates
            .iter()
            .filter(|c| c.status == LiquidationStatus::Watch)
            .count();

        // Preserve existing hot lists if cold_rpc transiently failed all chunks
        if ok_chunks > 0 {
            self.last_stats = LendingStats {
                total_borrowers: targets.len() + morpho_targets.len(),
                active_debt_borrowers,
                watch_count,
                ready_count,
                lowest_hf: lowest_hf.as_ref().map(|(h, _)| *h),
                lowest_hf_desc: lowest_hf.map(|(_, d)| d),
            };
            self.hot_aave_targets = new_hot_aave;
            self.hot_morpho_targets = new_hot_morpho;
        }

        for cand in &candidates {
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
        block_number: u64,
        usd_prices: &HashMap<String, f64>,
        trigger_hf_threshold: f64,
        telemetry: &mut ShadowTelemetry,
    ) -> Result<(Vec<ActionableLiquidation>, Option<u64>, Option<u64>, f64)> {
        let mut actionable = Vec::new();
        let mut calls: Vec<Call3> = Vec::new();

        // Collect unique Morpho markets referenced by hot watchlist
        let mut hot_mkts: Vec<([u8; 20], [u8; 32])> = Vec::new();
        let mut seen_mkts: HashSet<[u8; 32]> = HashSet::new();
        for mt in &self.hot_morpho_targets {
            if self.morpho_markets.contains_key(&mt.market_id) && seen_mkts.insert(mt.market_id) {
                hot_mkts.push((mt.morpho_addr, mt.market_id));
            }
        }

        // Prepend 0: getBlockNumber(), 1: getBasefee() in the exact same eth_call!
        calls.push(Call3 {
            target: self.mc3_addr,
            allow_failure: true,
            call_data: SEL_GET_BLOCK_NUMBER.to_vec(),
        });
        calls.push(Call3 {
            target: self.mc3_addr,
            allow_failure: true,
            call_data: SEL_GET_BASEFEE.to_vec(),
        });

        // Pack: [Aave getUserAccountData...] + [Morpho market() + oracle.price()...] + [Morpho position()...]
        let aave_start = calls.len();
        let aave_len = self.hot_aave_targets.len();
        for t in &self.hot_aave_targets {
            calls.push(Call3 {
                target: t.pool_addr,
                allow_failure: true,
                call_data: encode_get_user_account_data(&t.borrower_addr),
            });
        }
        let mkt_start = calls.len();
        for (morpho_addr, mid) in &hot_mkts {
            let meta = &self.morpho_markets[mid];
            calls.push(Call3 {
                target: *morpho_addr,
                allow_failure: true,
                call_data: encode_morpho_market(mid),
            });
            calls.push(Call3 {
                target: meta.oracle,
                allow_failure: true,
                call_data: SEL_MORPHO_ORACLE_PRICE.to_vec(),
            });
        }
        let pos_start = calls.len();
        for mt in &self.hot_morpho_targets {
            calls.push(Call3 {
                target: mt.morpho_addr,
                allow_failure: true,
                call_data: encode_morpho_position(&mt.market_id, &mt.borrower_addr),
            });
        }
        if calls.len() <= 2 {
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

        // 1. Decode hot Aave targets
        for (i, t) in self.hot_aave_targets.iter().enumerate() {
            let res = &results[aave_start + i];
            if !res.success || res.return_data.len() < 192 {
                continue;
            }
            let Ok(acct) = decode_aave_user_account_data(&res.return_data) else {
                continue;
            };
            if acct.total_debt_usd >= self.cfg.min_debt_usd
                && acct.health_factor.is_finite()
                && acct.health_factor < trigger_hf_threshold
            {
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

        // 2. Decode hot Morpho markets
        let mut live_mkts: HashMap<[u8; 32], (f64, f64, f64)> = HashMap::new();
        for (i, (_, mid)) in hot_mkts.iter().enumerate() {
            let mk_res = &results[mkt_start + i * 2];
            let px_res = &results[mkt_start + i * 2 + 1];
            if !mk_res.success || !px_res.success {
                continue;
            }
            if let (Ok(mk), Ok(ora_px)) = (
                decode_morpho_market(&mk_res.return_data),
                decode_morpho_oracle_price(&px_res.return_data),
            ) {
                if mk.total_borrow_shares > 0.0 && mk.total_borrow_assets > 0.0 && ora_px > 0.0 {
                    live_mkts.insert(*mid, (mk.total_borrow_assets, mk.total_borrow_shares, ora_px));
                }
            }
        }

        // 3. Decode hot Morpho positions
        for (i, mt) in self.hot_morpho_targets.iter().enumerate() {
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
            let Some(&(tot_bor_assets, tot_bor_shares, ora_px)) = live_mkts.get(&mt.market_id) else {
                continue;
            };
            let borrowed_assets = (pos.borrow_shares / tot_bor_shares) * tot_bor_assets;
            if borrowed_assets <= 0.0 {
                continue;
            }
            let coll_in_loan = (pos.collateral * ora_px) / 1e36;
            let hf = (coll_in_loan * meta.lltv) / borrowed_assets;
            if !hf.is_finite() || hf >= trigger_hf_threshold {
                continue;
            }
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
        let _ = aave_len;
        Ok((actionable, live_blk, live_bf, rpc_ms))
    }
}
