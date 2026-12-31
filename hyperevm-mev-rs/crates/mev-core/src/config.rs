use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ShadowConfig {
    pub network: NetworkConfig,
    pub scanner: ScannerConfig,
    pub lending: LendingConfig,
    #[serde(default)]
    pub execution: ExecutionConfig,
    #[serde(default)]
    pub precompiles: Vec<PrecompileConfig>,
    pub tokens: Vec<TokenConfig>,
    pub pools: Vec<PoolConfig>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExecutionConfig {
    /// Master switch: must stay false until HyperLiquidator is deployed & wallet funded with gas
    #[serde(default)]
    pub enabled: bool,
    /// When true, runs full eth_call simulations and logs [LIQ_SIM_OK] without broadcasting txs
    #[serde(default = "default_true")]
    pub dry_run: bool,
    /// Deployed HyperLiquidator.sol contract address on HyperEVM Mainnet (Chain ID 999)
    #[serde(default)]
    pub liquidator_contract: String,
    /// Optional Morpho Blue address for 0%-fee flashLoans on Aave-only chains (e.g. Arbitrum / Polygon)
    #[serde(default)]
    pub morpho_flashloan_address: String,
    /// Optional owner EOA address for dry-run eth_call `from` simulation before private key is set
    #[serde(default)]
    pub owner_address: String,
    /// Minimum net profit (USD) after gas required to pass simulation / execute
    #[serde(default = "default_min_net_profit_usd")]
    pub min_net_profit_usd: f64,
    /// Maximum fraction (%) of simulated profit allowed to be bid as EIP-1559 priority gas
    #[serde(default = "default_max_gas_cost_share_pct")]
    pub max_gas_cost_share_pct: f64,
    /// Hard ceiling on EIP-1559 priority fee (gwei)
    #[serde(default = "default_max_priority_fee_gwei")]
    pub max_priority_fee_gwei: f64,
    /// Minimum baseline EIP-1559 priority fee (gwei) to beat default 0.01-0.025 gwei bots
    #[serde(default = "default_min_priority_fee_gwei")]
    pub min_priority_fee_gwei: f64,
    /// Gas limit for Felix (Morpho Blue) atomic liquidations
    #[serde(default = "default_gas_limit_morpho")]
    pub gas_limit_morpho: u64,
    /// Gas limit for HyperLend (Aave V3) flash-liquidations
    #[serde(default = "default_gas_limit_aave")]
    pub gas_limit_aave: u64,
    /// Gas limit for HypurrFi (Euler V2 EVK + EVC batch) flash-liquidations
    #[serde(default = "default_gas_limit_euler")]
    pub gas_limit_euler: u64,
    /// Max live transactions broadcast per rolling 60-second window
    #[serde(default = "default_max_tx_per_minute")]
    pub max_tx_per_minute: usize,
    /// Per-borrower cooldown (seconds) between simulation/execution attempts
    #[serde(default = "default_borrower_cooldown_secs")]
    pub borrower_cooldown_secs: u64,
    /// Trigger simulation/execution when HF drops below this threshold (e.g. 1.0005)
    #[serde(default = "default_trigger_hf_threshold")]
    pub trigger_hf_threshold: f64,
    /// Danger-zone hot-watchlist HF threshold polled on fast cadence (e.g. 1.08)
    #[serde(default = "default_hot_watch_hf_threshold")]
    pub hot_watch_hf_threshold: f64,
    /// Fast polling interval (seconds) for danger-zone hot watchlist (1s = every block!)
    #[serde(default = "default_hot_poll_interval_secs")]
    pub hot_poll_interval_secs: u64,
    /// Optional path to Telegram notification script (reads message from stdin)
    #[serde(default)]
    pub telegram_notify_script: String,
    /// Minimum native gas balance warning threshold (e.g. 0.5 HYPE on HyperEVM, 0.001 ETH on Base)
    #[serde(default = "default_min_wallet_gas_warn")]
    pub min_wallet_gas_warn: f64,
}

fn default_min_wallet_gas_warn() -> f64 {
    0.5
}

fn default_true() -> bool {
    true
}
fn default_min_net_profit_usd() -> f64 {
    2.0
}
fn default_max_gas_cost_share_pct() -> f64 {
    35.0
}
fn default_max_priority_fee_gwei() -> f64 {
    50.0
}
fn default_min_priority_fee_gwei() -> f64 {
    0.15
}
fn default_gas_limit_morpho() -> u64 {
    750_000
}
fn default_gas_limit_aave() -> u64 {
    1_200_000
}
fn default_gas_limit_euler() -> u64 {
    1_600_000
}
fn default_max_tx_per_minute() -> usize {
    5
}
fn default_borrower_cooldown_secs() -> u64 {
    15
}
fn default_trigger_hf_threshold() -> f64 {
    1.0005
}
fn default_hot_watch_hf_threshold() -> f64 {
    1.08
}
fn default_hot_poll_interval_secs() -> u64 {
    3
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            dry_run: true,
            liquidator_contract: String::new(),
            morpho_flashloan_address: String::new(),
            owner_address: String::new(),
            min_net_profit_usd: default_min_net_profit_usd(),
            max_gas_cost_share_pct: default_max_gas_cost_share_pct(),
            max_priority_fee_gwei: default_max_priority_fee_gwei(),
            min_priority_fee_gwei: default_min_priority_fee_gwei(),
            gas_limit_morpho: default_gas_limit_morpho(),
            gas_limit_aave: default_gas_limit_aave(),
            gas_limit_euler: default_gas_limit_euler(),
            max_tx_per_minute: default_max_tx_per_minute(),
            borrower_cooldown_secs: default_borrower_cooldown_secs(),
            trigger_hf_threshold: default_trigger_hf_threshold(),
            hot_watch_hf_threshold: default_hot_watch_hf_threshold(),
            hot_poll_interval_secs: default_hot_poll_interval_secs(),
            telegram_notify_script: String::new(),
            min_wallet_gas_warn: default_min_wallet_gas_warn(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct NetworkConfig {
    pub chain_id: u64,
    #[serde(default = "default_chain_name")]
    pub chain_name: String,
    #[serde(default = "default_native_token_symbol")]
    pub native_token_symbol: String,
    #[serde(default = "default_rpc_env_var")]
    pub rpc_env_var: String,
    #[serde(default = "default_ws_env_var")]
    pub ws_env_var: String,
    /// Optional free/public RPC URL used for background cold sweeps, eth_getLogs, and periodic
    /// pool metadata refreshes so paid Alchemy RPC is reserved strictly for fast hot-list & execution!
    #[serde(default)]
    pub cold_rpc_url: Option<String>,
    /// Optional free/public WebSocket URL for zero-CU `eth_subscribe("newHeads")` block wakeups.
    /// When set alongside `use_evm_ws = true`, takes precedence over paid `ws_env_var`.
    #[serde(default)]
    pub cold_ws_url: Option<String>,
    /// Enable EVM WebSocket `newHeads` subscription (prefer free `cold_ws_url` for $0 CU!)
    #[serde(default = "default_true")]
    pub use_evm_ws: bool,
    /// In liquidation-only mode (empty `eval_sizes_usd`), only refresh DEX pool states periodically
    /// on `cold_rpc` every N seconds (+ immediately on fast `rpc` right before executing HF < 1.0!).
    #[serde(default)]
    pub pool_refresh_interval_secs: u64,
    /// Gentle inter-chunk sleep (ms) on `cold_rpc` Multicall3 full sweeps to avoid free RPC 429s.
    #[serde(default)]
    pub cold_chunk_delay_ms: u64,
    #[serde(default = "default_true")]
    pub hypercore_enabled: bool,
    pub default_rpc_url: String,
    pub hypercore_ws_url: String,
    pub multicall3_address: String,
    #[serde(default = "default_poll_interval_ms")]
    pub poll_interval_ms: u64,
    #[serde(default = "default_rpc_timeout_ms")]
    pub rpc_timeout_ms: u64,
}

fn default_chain_name() -> String {
    "HyperEVM".to_string()
}
fn default_native_token_symbol() -> String {
    "WHYPE".to_string()
}
fn default_rpc_env_var() -> String {
    "HYPEREVM_RPC_URL".to_string()
}
fn default_ws_env_var() -> String {
    "HYPEREVM_WS_URL".to_string()
}
fn default_poll_interval_ms() -> u64 {
    1500
}
fn default_rpc_timeout_ms() -> u64 {
    8000
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ScannerConfig {
    pub eval_sizes_usd: Vec<f64>,
    pub max_notional_usd: f64,
    pub min_pool_virtual_liq_usd: f64,
    pub max_sim_price_impact_bps: f64,
    pub min_atomic_net_bps: f64,
    pub min_atomic_net_usd: f64,
    pub hypercore_taker_fee_bps: f64,
    pub min_cross_layer_net_bps: f64,
    pub min_cross_layer_net_usd: f64,
    pub gas_cost_2hop_usd: f64,
    pub gas_cost_3hop_usd: f64,
    pub gas_cost_cross_layer_usd: f64,
    pub summary_interval_secs: u64,
    pub shadow_log_path: String,
    pub borrowers_store_path: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LendingConfig {
    pub enabled: bool,
    pub logs_block_span: u64,
    pub logs_poll_interval_secs: u64,
    pub max_backfill_blocks: u64,
    pub hf_poll_interval_secs: u64,
    pub oracle_shock_trigger_pct: f64,
    pub min_debt_usd: f64,
    pub hf_watch_threshold: f64,
    pub hf_liq_threshold: f64,
    pub default_liq_bonus_bps: f64,
    pub liq_swap_slippage_bps: f64,
    pub liq_gas_usd: f64,
    /// Lag behind latest block for eth_getLogs to avoid indexer tip race errors
    #[serde(default = "default_logs_safe_head_lag")]
    pub logs_safe_head_lag: u64,
    /// Prune repaid (zero-debt) borrowers after HF scans to keep large-chain polling fast
    #[serde(default)]
    pub prune_zero_debt: bool,
    /// Periodic FREE Morpho GraphQL full-history borrower sync interval in seconds (0 disables; default 6h).
    /// Captures historical old loans (`HF <= 1.35`) opened months ago at $0 Alchemy CU!
    #[serde(default = "default_morpho_gql_interval_secs")]
    pub morpho_gql_interval_secs: u64,
    #[serde(default)]
    pub protocols: Vec<LendingProtocolConfig>,
}

fn default_logs_safe_head_lag() -> u64 {
    12
}

fn default_morpho_gql_interval_secs() -> u64 {
    21_600
}

fn default_lending_kind() -> String {
    "aave_v3".to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LendingProtocolConfig {
    pub name: String,
    /// Protocol adapter kind: "aave_v3" (default), "euler_v2", or "morpho_blue"
    #[serde(default = "default_lending_kind")]
    pub kind: String,
    pub pool_address: String,
    pub flashloan_fee_bps: f64,
    /// Optional per-protocol eth_getLogs block span override (e.g. sparse Euler vaults)
    #[serde(default)]
    pub logs_block_span: Option<u64>,
    /// Optional per-protocol historical backfill depth override in blocks
    #[serde(default)]
    pub max_backfill_blocks: Option<u64>,
    /// Optional Morpho Blue bytes32 marketId allowlist (filters eth_getLogs via topics[1])
    #[serde(default)]
    pub market_allowlist: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PrecompileConfig {
    pub symbol: String,
    pub quote: String,
    /// "perp" or "spot"
    pub kind: String,
    pub oracle_index: Option<u32>,
    pub bbo_index: Option<u32>,
    pub oracle_scale: Option<f64>,
    pub bbo_scale: Option<f64>,
    pub ws_coin: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TokenConfig {
    pub symbol: String,
    pub address: String,
    pub decimals: u8,
    #[serde(default)]
    pub is_stable: bool,
    #[serde(default)]
    pub hc_symbol: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PoolConfig {
    pub name: String,
    pub dex: String,
    /// "v3", "cl", or "algebra"
    pub kind: String,
    pub address: String,
    pub token_a: String,
    pub token_b: String,
    pub fee_bps: f64,
}

/// Resolved pool with canonical Uniswap V3 token0 < token1 ordering.
#[derive(Debug, Clone)]
pub struct ResolvedPool {
    pub id: usize,
    pub name: String,
    pub dex: String,
    pub kind: String,
    pub address: [u8; 20],
    pub address_hex: String,
    pub token0: TokenConfig,
    pub token1: TokenConfig,
    pub fee_bps: f64,
}

impl ShadowConfig {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let content = std::fs::read_to_string(path.as_ref())
            .with_context(|| format!("failed to read config {}", path.as_ref().display()))?;
        let cfg: Self = toml::from_str(&content)
            .with_context(|| format!("failed to parse TOML {}", path.as_ref().display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        let _ = crate::abi::parse_address(&self.network.multicall3_address)
            .context("invalid multicall3_address")?;
        let mut tok_map = HashMap::new();
        for t in &self.tokens {
            let _ = crate::abi::parse_address(&t.address)
                .with_context(|| format!("invalid token address for {}", t.symbol))?;
            tok_map.insert(t.symbol.as_str(), t);
        }
        for p in &self.pools {
            let _ = crate::abi::parse_address(&p.address)
                .with_context(|| format!("invalid pool address for {}", p.name))?;
            if !tok_map.contains_key(p.token_a.as_str()) {
                return Err(anyhow!("pool {} references unknown token_a {}", p.name, p.token_a));
            }
            if !tok_map.contains_key(p.token_b.as_str()) {
                return Err(anyhow!("pool {} references unknown token_b {}", p.name, p.token_b));
            }
            if p.token_a == p.token_b {
                return Err(anyhow!("pool {} has identical token_a and token_b", p.name));
            }
        }
        for lp in &self.lending.protocols {
            let _ = crate::abi::parse_address(&lp.pool_address)
                .with_context(|| format!("invalid lending pool address for {}", lp.name))?;
            if !matches!(lp.kind.as_str(), "aave_v3" | "euler_v2" | "morpho_blue") {
                return Err(anyhow!(
                    "lending protocol {} has unsupported kind {} (expected aave_v3, euler_v2, or morpho_blue)",
                    lp.name,
                    lp.kind
                ));
            }
        }
        if !self.execution.liquidator_contract.trim().is_empty() {
            let _ = crate::abi::parse_address(&self.execution.liquidator_contract)
                .context("invalid execution.liquidator_contract")?;
        }
        if !self.execution.morpho_flashloan_address.trim().is_empty() {
            let _ = crate::abi::parse_address(&self.execution.morpho_flashloan_address)
                .context("invalid execution.morpho_flashloan_address")?;
        }
        if !self.execution.owner_address.trim().is_empty() {
            let _ = crate::abi::parse_address(&self.execution.owner_address)
                .context("invalid execution.owner_address")?;
        }
        Ok(())
    }

    pub fn token_map(&self) -> HashMap<String, TokenConfig> {
        self.tokens
            .iter()
            .map(|t| (t.symbol.clone(), t.clone()))
            .collect()
    }

    pub fn resolve_pools(&self) -> Result<Vec<ResolvedPool>> {
        let tmap = self.token_map();
        let mut out = Vec::with_capacity(self.pools.len());
        for (id, p) in self.pools.iter().enumerate() {
            let ta = tmap
                .get(&p.token_a)
                .ok_or_else(|| anyhow!("missing token {}", p.token_a))?
                .clone();
            let tb = tmap
                .get(&p.token_b)
                .ok_or_else(|| anyhow!("missing token {}", p.token_b))?
                .clone();
            let addr_a = crate::abi::parse_address(&ta.address)?;
            let addr_b = crate::abi::parse_address(&tb.address)?;
            let (token0, token1) = if addr_a < addr_b { (ta, tb) } else { (tb, ta) };
            let address = crate::abi::parse_address(&p.address)?;
            out.push(ResolvedPool {
                id,
                name: p.name.clone(),
                dex: p.dex.clone(),
                kind: p.kind.clone(),
                address,
                address_hex: p.address.to_lowercase(),
                token0,
                token1,
                fee_bps: p.fee_bps,
            });
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_real_shadow_toml_validates_and_resolves() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../config/shadow.toml");
        let cfg = ShadowConfig::load(&path).expect("config/shadow.toml should load cleanly");
        let pools = cfg.resolve_pools().expect("all pools should resolve");
        assert!(pools.len() >= 30, "expected >=30 active pools, got {}", pools.len());
        assert!(
            cfg.lending.protocols.len() >= 2,
            "expected >=2 lending protocols, got {}",
            cfg.lending.protocols.len()
        );
    }

    #[test]
    fn test_real_base_toml_validates_and_resolves() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../config/base.toml");
        let cfg = ShadowConfig::load(&path).expect("config/base.toml should load cleanly");
        let pools = cfg.resolve_pools().expect("all Base pools should resolve");
        assert!(pools.len() >= 25, "expected >=25 Base pools, got {}", pools.len());
        assert!(
            cfg.lending.protocols.len() >= 2,
            "expected >=2 Base lending protocols, got {}",
            cfg.lending.protocols.len()
        );
    }

    #[test]
    fn test_real_arbitrum_toml_validates_and_resolves() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../config/arbitrum.toml");
        let cfg = ShadowConfig::load(&path).expect("config/arbitrum.toml should load cleanly");
        assert_eq!(cfg.network.chain_id, 42161);
        assert!(
            !cfg.execution.enabled || !cfg.execution.liquidator_contract.trim().is_empty(),
            "enabled Arbitrum config must specify liquidator_contract"
        );
        let pools = cfg.resolve_pools().expect("all Arbitrum pools should resolve");
        assert!(pools.len() >= 30, "expected >=30 Arbitrum pools, got {}", pools.len());
    }

    #[test]
    fn test_real_polygon_toml_validates_and_resolves() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../config/polygon.toml");
        let cfg = ShadowConfig::load(&path).expect("config/polygon.toml should load cleanly");
        assert_eq!(cfg.network.chain_id, 137);
        assert!(!cfg.execution.enabled, "Polygon shadow config must keep execution disabled");
        assert!(cfg.execution.dry_run, "Polygon shadow config must keep dry_run=true");
        let pools = cfg.resolve_pools().expect("all Polygon pools should resolve");
        assert!(pools.len() >= 30, "expected >=30 Polygon pools, got {}", pools.len());
    }
}
