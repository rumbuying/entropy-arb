use anyhow::{anyhow, Context, Result};
use futures_util::future::join_all;
use mev_core::abi::{
    aave_user_using_as_collateral, decode_aave_reserve_data, decode_address_array,
    decode_erc20_symbol, encode_aave_get_reserve_data, encode_aave_get_user_configuration,
    encode_balance_of, encode_liquidate_aave, encode_liquidate_morpho, format_address,
    parse_address, read_address_word, read_u128_word, Call3, SEL_AAVE_GET_RESERVES_LIST,
    SEL_ERC20_SYMBOL, SEL_OWNER,
};
use mev_core::config::{ExecutionConfig, LendingProtocolConfig, ResolvedPool, ShadowConfig};
use mev_core::math::PoolState;
use mev_core::route::find_best_swap_routes;
use mev_core::tx::{Eip1559Tx, EvmSigner};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

const TOPIC_LIQ_EXECUTED: &str =
    "0x8e52db4673ae20e930cf17a9a76eadf6e1b0ee75c7cac9fc69bff5ee9ce29f1c";

use crate::lending_sync::ActionableLiquidation;
use crate::rpc::EvmRpcClient;

#[derive(Debug, Clone)]
struct AaveReserveMeta {
    reserve_id: u16,
    asset: [u8; 20],
    symbol: String,
    decimals: u8,
    is_stable: bool,
    a_token: [u8; 20],
    variable_debt_token: [u8; 20],
    liq_bonus_bps: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct GasBid {
    pub priority_fee_wei: u128,
    pub max_fee_wei: u128,
    pub est_gas_usd: f64,
    pub net_after_gas_usd: f64,
}

/// Computes a dynamic EIP-1559 gas bid that scales priority fee proportionally to simulated
/// profit while enforcing strict `max_gas_cost_share_pct`, `max_priority_fee_gwei`, and
/// `min_net_profit_usd` guardrails. Returns `None` if gas would consume too much profit.
pub fn compute_dynamic_gas_bid(
    profit_usd: f64,
    basefee_wei: u64,
    gas_limit: u64,
    hype_usd: f64,
    cfg: &ExecutionConfig,
) -> Option<GasBid> {
    if !profit_usd.is_finite() || profit_usd <= 0.0 || gas_limit == 0 || hype_usd <= 0.0 {
        return None;
    }
    let share = (cfg.max_gas_cost_share_pct / 100.0).min(0.80).max(0.01);
    let max_gas_budget_usd = profit_usd * share;
    let gas_f = gas_limit as f64;
    let base_cost_usd = ((basefee_wei as f64) * gas_f / 1e18) * hype_usd;

    let tip_budget_usd = (max_gas_budget_usd - base_cost_usd).max(0.0);
    let budget_tip_wei = ((tip_budget_usd / hype_usd) * 1e18 / gas_f).floor().max(0.0) as u128;
    let min_tip_wei = (cfg.min_priority_fee_gwei.max(0.001) * 1e9).round() as u128;
    let max_tip_wei = (cfg.max_priority_fee_gwei.max(cfg.min_priority_fee_gwei) * 1e9).round() as u128;

    let priority_fee_wei = if budget_tip_wei < min_tip_wei {
        min_tip_wei
    } else if budget_tip_wei > max_tip_wei {
        max_tip_wei
    } else {
        budget_tip_wei
    };

    let effective_gas_wei = (basefee_wei as u128).saturating_add(priority_fee_wei);
    let est_gas_usd = ((effective_gas_wei as f64) * gas_f / 1e18) * hype_usd;
    let net_after_gas_usd = profit_usd - est_gas_usd;

    if net_after_gas_usd < cfg.min_net_profit_usd {
        return None;
    }
    if est_gas_usd > max_gas_budget_usd && est_gas_usd > 0.25 {
        return None;
    }

    let max_fee_wei = (basefee_wei as u128)
        .saturating_mul(2)
        .saturating_add(priority_fee_wei)
        .max(priority_fee_wei.saturating_add(100_000_000)); // >= tip + 0.1 gwei base headroom

    Some(GasBid {
        priority_fee_wei,
        max_fee_wei,
        est_gas_usd,
        net_after_gas_usd,
    })
}

// A borrower may have several markets with the same display symbol.
#[derive(Clone, Copy, Debug, Hash, Eq, PartialEq)]
struct PositionKey {
    pool: [u8; 20],
    market: Option<[u8; 32]>,
    borrower: [u8; 20],
}

impl ActionableLiquidation {
    fn identity(&self) -> (PositionKey, f64) {
        match self {
            Self::Morpho { morpho_addr, market_id, borrower, health_factor, .. } => (
                PositionKey { pool: *morpho_addr, market: Some(*market_id), borrower: *borrower },
                *health_factor,
            ),
            Self::Aave { pool_addr, borrower, health_factor, .. } => (
                PositionKey { pool: *pool_addr, market: None, borrower: *borrower },
                *health_factor,
            ),
        }
    }
}

#[derive(Default)]
struct Attempts {
    last: Option<(Instant, bool)>,
    pending_hash: Option<String>,
}

impl Attempts {
    fn eligible(&self, now: Instant, hf: f64, cooldown: Duration) -> bool {
        if !hf.is_finite() || hf < 0.0 {
            return false;
        }
        match self.last {
            Some((at, was_healthy)) if now.duration_since(at) < cooldown => {
                was_healthy && hf < 1.0
            }
            _ => true,
        }
    }

    fn begin(&mut self, now: Instant, hf: f64) -> bool {
        if self.pending_hash.is_some() {
            return false;
        }
        self.last = Some((now, hf >= 1.0));
        true
    }
}


pub struct LiquidationExecutor {
    cfg: ExecutionConfig,
    chain_id: u64,
    chain_name: String,
    native_token_symbol: String,
    live_mode: bool,
    morpho_addr: Option<[u8; 20]>,
    liquidator_contract: Option<[u8; 20]>,
    owner_addr: Option<[u8; 20]>,
    signer: Option<EvmSigner>,
    token_meta: HashMap<[u8; 20], (String, u8, bool)>,
    aave_reserves: HashMap<[u8; 20], Vec<AaveReserveMeta>>,
    attempts: HashMap<PositionKey, Attempts>,
    recent_txs: VecDeque<Instant>,
    exec_log_path: PathBuf,
}

/// Fixed USD liquidation size tiers tested BEFORE route discovery on whale positions
/// (strictly NO 5% share floor — a $69.5M whale tests exact $2.5k / $10k / $25k / $50k / $150k chunks!).
const WHALE_TIER_USD_CAPS: &[(&str, f64)] = &[
    ("cap_150k", 150_000.0),
    ("cap_50k", 50_000.0),
    ("cap_25k", 25_000.0),
    ("cap_10k", 10_000.0),
    ("cap_2.5k", 2_500.0),
];

#[derive(Debug, Clone)]
pub struct PlannedMorphoTier {
    pub label: String,
    pub seized_assets: u128,
    pub repaid_shares: u128,
    pub target_usd: f64,
    pub route: mev_core::route::SwapRouteCandidate,
}

#[derive(Debug, Clone)]
pub struct MorphoTierPlan {
    pub routable: Vec<PlannedMorphoTier>,
    pub rejected_reasons: Vec<String>,
}

/// Pure, testable Morpho tier & per-tier route planner:
/// 1) Generates candidate sizes FIRST (strict USD caps with ZERO 5% minimum share floor!),
/// 2) Calls `find_best_swap_routes` INDEPENDENTLY for each tier's scaled collateral amount,
/// 3) Preserves BOTH best estimated route AND direct 1-hop fallback per tier so thin 3-hop
///    altcoin paths (which may hit Slipstream `IG` gas guards) never blind smaller tiers!
#[allow(clippy::too_many_arguments)]
pub fn plan_morpho_tiered_routes(
    collateral_token: [u8; 20],
    loan_token: [u8; 20],
    borrow_shares_raw: u128,
    collateral_raw: u128,
    collateral_human: f64,
    debt_usd: f64,
    pools: &[ResolvedPool],
    pool_states: &HashMap<usize, PoolState>,
) -> MorphoTierPlan {
    plan_morpho_tiered_routes_with_hf(
        collateral_token,
        loan_token,
        borrow_shares_raw,
        collateral_raw,
        collateral_human,
        debt_usd,
        0.95,
        pools,
        pool_states,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn plan_morpho_tiered_routes_with_hf(
    collateral_token: [u8; 20],
    loan_token: [u8; 20],
    borrow_shares_raw: u128,
    collateral_raw: u128,
    collateral_human: f64,
    debt_usd: f64,
    health_factor: f64,
    pools: &[ResolvedPool],
    pool_states: &HashMap<usize, PoolState>,
) -> MorphoTierPlan {
    // Ordered list of (label, seized_assets, repaid_shares, target_usd, est_coll_human)
    let mut raw_tiers: Vec<(String, u128, u128, f64, f64)> = Vec::new();

    if debt_usd > 0.0 && borrow_shares_raw > 0 {
        // Always evaluate 100% shares (if within pool depth it captures max profit; if too large it
        // cleanly rejects without blocking smaller capped tiers below!)
        raw_tiers.push((
            "100%_shares".into(),
            0,
            borrow_shares_raw,
            debt_usd,
            collateral_human,
        ));
        // Only try full collateral seizure in bad-debt regime (HF < 0.96); for HF >= 0.96,
        // seizing 100% collateral mathematically exceeds borrowShares and panics with 0x11.
        if collateral_raw > 0 && health_factor.is_finite() && health_factor < 0.96 {
            raw_tiers.push((
                "100%_coll".into(),
                collateral_raw,
                0,
                debt_usd,
                collateral_human,
            ));
        }
        if debt_usd > 15_000.0 && borrow_shares_raw > 10 {
            for &(lbl, cap_usd) in WHALE_TIER_USD_CAPS {
                if cap_usd < debt_usd * 0.85 {
                    let frac = (cap_usd / debt_usd).min(1.0);
                    let shares = ((borrow_shares_raw as f64) * frac).floor() as u128;
                    if shares > 0 && shares < borrow_shares_raw {
                        raw_tiers.push((
                            lbl.to_string(),
                            0,
                            shares,
                            cap_usd,
                            (collateral_human * frac).max(1e-9),
                        ));
                    }
                }
            }
        } else if debt_usd > 3_000.0 && borrow_shares_raw > 10 {
            let half = borrow_shares_raw / 2;
            if half > 0 {
                raw_tiers.push((
                    "50%_shares".into(),
                    0,
                    half,
                    debt_usd * 0.5,
                    collateral_human * 0.5,
                ));
            }
        }
    }

    let mut routable: Vec<PlannedMorphoTier> = Vec::new();
    let mut rejected_reasons: Vec<String> = Vec::new();
    let max_candidates = 12usize;

    for (lbl, seized, shares, target_usd, est_coll) in raw_tiers {
        let want_routes = if routable.is_empty() { 3 } else { 2 };
        let routes = find_best_swap_routes(
            collateral_token,
            loan_token,
            est_coll,
            pools,
            pool_states,
            3,
            want_routes,
        );
        if routes.is_empty() {
            rejected_reasons.push(format!("{}(${:.0}):no_route_or_impact>15%", lbl, target_usd));
            continue;
        }
        // Keep up to 3 diverse routes on the first routable tier (#1 overall + #1 direct 1-hop + #2 overall),
        // and #1 + direct 1-hop fallback on subsequent tiers whenever #1 is multi-hop!
        let take_n = if routable.is_empty() {
            3
        } else if routes[0].steps.len() > 1 {
            2
        } else {
            1
        };
        for r in routes.into_iter().take(take_n) {
            if routable.len() >= max_candidates {
                break;
            }
            routable.push(PlannedMorphoTier {
                label: lbl.clone(),
                seized_assets: seized,
                repaid_shares: shares,
                target_usd,
                route: r,
            });
        }
        if routable.len() >= max_candidates {
            break;
        }
    }

    MorphoTierPlan {
        routable,
        rejected_reasons,
    }
}

#[derive(Debug, Clone)]
pub struct PlannedAaveTier {
    pub label: String,
    pub debt_to_cover: u128,
    pub use_morpho_fl: bool,
    pub target_usd: f64,
    pub route: mev_core::route::SwapRouteCandidate,
}

#[derive(Debug, Clone)]
pub struct AaveTierPlan {
    pub routable: Vec<PlannedAaveTier>,
    pub rejected_reasons: Vec<String>,
}

/// Pure, testable Aave V3 tier & per-tier route planner:
/// Probes routes per USD-capped debt tier, protects against Aave V3.3 `MustNotLeaveDust()` on
/// full 100% liquidations via 0bp Morpho flashLoan headroom, and keeps direct 1-hop fallback per tier.
#[allow(clippy::too_many_arguments)]
pub fn plan_aave_tiered_routes(
    collateral_token: [u8; 20],
    debt_token: [u8; 20],
    c_human: f64,
    c_usd: f64,
    d_raw: u128,
    d_usd: f64,
    close_factor: f64,
    liq_bonus_bps: f64,
    morpho_bal: u128,
    pools: &[ResolvedPool],
    pool_states: &HashMap<usize, PoolState>,
) -> AaveTierPlan {
    let eff_close_factor = if close_factor >= 0.999 || d_usd < 2_000.0 || c_usd < 2_000.0 {
        1.0
    } else {
        close_factor.clamp(0.01, 1.0)
    };
    let bonus_mult = 1.0 + (liq_bonus_bps.max(500.0) / 10_000.0);
    let max_by_coll_usd = c_usd / bonus_mult;
    let max_cover_usd = (d_usd * eff_close_factor).min(max_by_coll_usd);
    if max_cover_usd <= 0.0 || d_usd <= 0.0 || d_raw == 0 {
        return AaveTierPlan {
            routable: Vec::new(),
            rejected_reasons: vec!["zero_coverable_debt".into()],
        };
    }

    let mut raw_tiers: Vec<(String, f64)> = vec![("full".into(), max_cover_usd)];
    if max_cover_usd > 15_000.0 {
        for &(lbl, cap_usd) in WHALE_TIER_USD_CAPS {
            if cap_usd < max_cover_usd * 0.85 {
                raw_tiers.push((lbl.to_string(), cap_usd));
            }
        }
    } else if max_cover_usd > 3_000.0 {
        raw_tiers.push(("half".into(), max_cover_usd * 0.5));
    }

    let mut routable: Vec<PlannedAaveTier> = Vec::new();
    let mut rejected_reasons: Vec<String> = Vec::new();
    let max_candidates = 12usize;

    for (lbl, tier_usd) in raw_tiers {
        let ratio = (tier_usd / d_usd).min(eff_close_factor).max(0.0);
        let base_cover_raw = (((d_raw as f64) * ratio).floor() as u128).max(1);
        // Aave V3.3 enforces MustNotLeaveDust() when leftover debt or collateral < $1,000.
        // On a 100% close funded by 0%-fee Morpho flashLoan, borrow 101% of `d_raw` so Aave's
        // `liquidationCall` automatically clamps to the exact wei of debt/collateral with zero
        // leftover dust (unused flashLoan stays in HyperLiquidator and repays Morpho at 0bp!).
        let full_debt_buf = d_raw.saturating_add((d_raw / 100).max(1));
        let (cover_raw, use_morpho_fl) = if lbl == "full" && eff_close_factor >= 0.999 {
            if morpho_bal >= full_debt_buf {
                (full_debt_buf, true)
            } else if morpho_bal >= base_cover_raw {
                let head = base_cover_raw
                    .saturating_add((base_cover_raw / 20).max(1))
                    .min(full_debt_buf)
                    .min(morpho_bal);
                (head, true)
            } else {
                let small_buf = if d_usd <= max_by_coll_usd * 1.02 {
                    d_raw.saturating_add((d_raw / 500).max(1))
                } else {
                    base_cover_raw
                };
                (small_buf, false)
            }
        } else {
            (base_cover_raw, morpho_bal >= base_cover_raw)
        };
        let est_seized_coll_usd = (tier_usd * bonus_mult).min(c_usd);
        let est_coll_human = if c_usd > 0.0 {
            c_human * (est_seized_coll_usd / c_usd).min(1.0)
        } else {
            c_human
        };
        let routes = find_best_swap_routes(
            collateral_token,
            debt_token,
            est_coll_human.max(1e-9),
            pools,
            pool_states,
            3,
            2,
        );
        if routes.is_empty() {
            rejected_reasons.push(format!("{}(${:.0}):no_route_or_impact>15%", lbl, tier_usd));
            continue;
        }
        let full_lbl = if lbl == "full" {
            if use_morpho_fl {
                "full_morpho_0bp_fl".to_string()
            } else {
                "full_aave_fl".to_string()
            }
        } else if use_morpho_fl {
            format!("{}_morpho_0bp", lbl)
        } else {
            format!("{}_aave_fl", lbl)
        };
        let take_n = if routable.is_empty() || routes[0].steps.len() > 1 {
            2
        } else {
            1
        };
        for r in routes.into_iter().take(take_n) {
            if routable.len() >= max_candidates {
                break;
            }
            routable.push(PlannedAaveTier {
                label: full_lbl.clone(),
                debt_to_cover: cover_raw,
                use_morpho_fl,
                target_usd: tier_usd,
                route: r,
            });
        }
        if routable.len() >= max_candidates {
            break;
        }
    }

    AaveTierPlan {
        routable,
        rejected_reasons,
    }
}

impl LiquidationExecutor {
    pub fn new(
        shadow_cfg: &ShadowConfig,
        live_mode: bool,
        private_key_opt: Option<&str>,
    ) -> Result<Self> {
        let cfg = shadow_cfg.execution.clone();
        let morpho_addr = if !cfg.morpho_flashloan_address.trim().is_empty() {
            parse_address(&cfg.morpho_flashloan_address).ok()
        } else {
            shadow_cfg
                .lending
                .protocols
                .iter()
                .find(|p| p.kind == "morpho_blue")
                .and_then(|p| parse_address(&p.pool_address).ok())
        };

        let liquidator_contract = if cfg.liquidator_contract.trim().is_empty() {
            None
        } else {
            Some(
                parse_address(&cfg.liquidator_contract)
                    .context("invalid execution.liquidator_contract")?,
            )
        };

        let mut owner_addr = if cfg.owner_address.trim().is_empty() {
            None
        } else {
            Some(parse_address(&cfg.owner_address).context("invalid execution.owner_address")?)
        };

        let signer = if live_mode && cfg.enabled && !cfg.dry_run {
            let pk = private_key_opt
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    anyhow!(
                        "LIQUIDATOR_PRIVATE_KEY env var is required when --live and execution.dry_run=false"
                    )
                })?;
            let s = EvmSigner::from_hex(pk)?;
            owner_addr = Some(s.address());
            Some(s)
        } else {
            None
        };

        if live_mode && cfg.enabled && liquidator_contract.is_none() {
            return Err(anyhow!(
                "execution.liquidator_contract must be set in config before running --live"
            ));
        }

        let mut token_meta = HashMap::new();
        for t in &shadow_cfg.tokens {
            if let Ok(a) = parse_address(&t.address) {
                token_meta.insert(a, (t.symbol.clone(), t.decimals, t.is_stable));
            }
        }

        let exec_log_path = PathBuf::from(format!("logs/executions_{}.jsonl", shadow_cfg.network.chain_id));
        Ok(Self {
            cfg,
            chain_id: shadow_cfg.network.chain_id,
            chain_name: shadow_cfg.network.chain_name.clone(),
            native_token_symbol: shadow_cfg.network.native_token_symbol.clone(),
            live_mode,
            morpho_addr,
            liquidator_contract,
            owner_addr,
            signer,
            token_meta,
            aave_reserves: HashMap::new(),
            attempts: HashMap::new(),
            recent_txs: VecDeque::new(),
            exec_log_path,
        })
    }

    pub fn is_live_armed(&self) -> bool {
        self.live_mode && self.cfg.enabled && !self.cfg.dry_run && self.signer.is_some()
    }

    /// Returns true if at least one actionable item is outside borrower cooldown (or crossed
    /// from healthy preflight into HF < 1.0), allowing the caller to skip unnecessary on-demand
    /// pool syncs when all items are throttled while still letting `handle_actionable` clear
    /// confirmed `pending_hash` entries once cooldown elapses.
    pub fn has_eligible_actionable(&self, items: &[ActionableLiquidation]) -> bool {
        let now = Instant::now();
        let cooldown = Duration::from_secs(self.cfg.borrower_cooldown_secs);
        items.iter().any(|item| {
            let (key, hf) = item.identity();
            match self.attempts.get(&key) {
                None => hf.is_finite() && hf >= 0.0,
                Some(a) => a.eligible(now, hf, cooldown),
            }
        })
    }

    /// Runs startup on-chain sanity checks: verifies `HyperLiquidator.owner()` matches our
    /// signer (in live mode) and reports native HYPE gas balance.
    pub async fn startup_verify(&mut self, rpc: &EvmRpcClient) -> Result<()> {
        let Some(liq_addr) = self.liquidator_contract else {
            info!(
                mode = "shadow-route-only",
                "HyperLiquidator contract not configured yet; executor will only log route readiness on HF < 1.0"
            );
            return Ok(());
        };
        let liq_hex = format_address(&liq_addr);
        let (raw, _) = rpc
            .eth_call(&liq_hex, &SEL_OWNER)
            .await
            .with_context(|| format!("failed to call owner() on liquidator_contract {}", liq_hex))?;
        let onchain_owner = read_address_word(&raw, 0)
            .context("invalid owner() return data from HyperLiquidator")?;

        if let Some(signer) = &self.signer {
            if signer.address() != onchain_owner {
                return Err(anyhow!(
                    "CRITICAL MISMATCH: LIQUIDATOR_PRIVATE_KEY derives {} but HyperLiquidator({}) owner() is {}",
                    signer.address_hex(),
                    liq_hex,
                    format_address(&onchain_owner)
                ));
            }
        } else if self.owner_addr.is_none() {
            self.owner_addr = Some(onchain_owner);
        }

        let check_addr = self.owner_addr.unwrap_or(onchain_owner);
        let bal_wei = rpc.eth_get_balance(&format_address(&check_addr)).await.unwrap_or(0);
        let bal_native = (bal_wei as f64) / 1e18;

        info!(
            chain = %self.chain_name,
            liquidator = %liq_hex,
            owner = %format_address(&check_addr),
            wallet_native = format!("{:.6} {}", bal_native, self.native_token_symbol),
            live_armed = self.is_live_armed(),
            dry_run = self.cfg.dry_run,
            min_net_profit_usd = self.cfg.min_net_profit_usd,
            "verified HyperLiquidator on-chain owner & gas balance"
        );
        if self.is_live_armed() && bal_native < self.cfg.min_wallet_gas_warn {
            warn!(
                chain = %self.chain_name,
                wallet_native = format!("{:.6} {}", bal_native, self.native_token_symbol),
                min_warn = self.cfg.min_wallet_gas_warn,
                "hot wallet native gas balance is low!"
            );
        }
        Ok(())
    }

    /// Pre-warms Aave V3 reserve metadata once at startup on free `cold_rpc` so the very first
    /// live `HF < 1.0` Aave liquidation skips 2 sequential RPC round-trips (~50ms faster, $0 CU!).
    pub async fn prewarm_aave_reserves(
        &mut self,
        cold_rpc: &EvmRpcClient,
        protocols: &[LendingProtocolConfig],
    ) {
        for p in protocols {
            if p.kind == "aave_v3" {
                if let Ok(pool_addr) = parse_address(&p.pool_address) {
                    if let Err(e) = self.ensure_aave_reserves_loaded(cold_rpc, pool_addr).await {
                        warn!(protocol = %p.name, "Aave V3 startup reserve prewarm deferred: {:#}", e);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn handle_actionable(
        &mut self,
        rpc: &EvmRpcClient,
        block_number: u64,
        basefee_wei: u64,
        pools: &[ResolvedPool],
        pool_states: &HashMap<usize, PoolState>,
        usd_prices: &HashMap<String, f64>,
        items: &[ActionableLiquidation],
        detect_t0: Instant,
        pool_sync_ms: f64,
        trigger_source: &str,
    ) {
        if items.is_empty() {
            return;
        }
        for item in items {
            let (key, hf) = item.identity();
            let attempts = self.attempts.entry(key).or_default();
            let cooldown = Duration::from_secs(self.cfg.borrower_cooldown_secs);
            if !attempts.eligible(Instant::now(), hf, cooldown) {
                continue;
            }
            // A healthy preflight can itself land on a newer, liquidatable block.
            // Never bypass a pending transaction, even after the receipt watcher times out.
            if let Some(hash) = &attempts.pending_hash {
                match rpc.eth_get_transaction_receipt(hash).await {
                    Ok(Some(_)) => attempts.pending_hash = None,
                    Ok(None) => continue,
                    Err(e) => {
                        warn!(tx_hash = %hash, "pending liquidation receipt unavailable: {:#}", e);
                        continue;
                    }
                }
            }
            if !attempts.begin(Instant::now(), hf) {
                continue;
            }

            match item {
                ActionableLiquidation::Morpho { .. } => {
                    if let Err(e) = self
                        .process_morpho(
                            rpc,
                            block_number,
                            basefee_wei,
                            pools,
                            pool_states,
                            usd_prices,
                            item,
                            detect_t0,
                            pool_sync_ms,
                            trigger_source,
                        )
                        .await
                    {
                        warn!(?key, "Morpho liquidation simulation/exec error: {:#}", e);
                    }
                }
                ActionableLiquidation::Aave { .. } => {
                    if let Err(e) = self
                        .process_aave(
                            rpc,
                            block_number,
                            basefee_wei,
                            pools,
                            pool_states,
                            usd_prices,
                            item,
                            detect_t0,
                            pool_sync_ms,
                            trigger_source,
                        )
                        .await
                    {
                        warn!(?key, "Aave liquidation simulation/exec error: {:#}", e);
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_morpho(
        &mut self,
        rpc: &EvmRpcClient,
        block_number: u64,
        basefee_wei: u64,
        pools: &[ResolvedPool],
        pool_states: &HashMap<usize, PoolState>,
        usd_prices: &HashMap<String, f64>,
        item: &ActionableLiquidation,
        detect_t0: Instant,
        pool_sync_ms: f64,
        trigger_source: &str,
    ) -> Result<()> {
        let ActionableLiquidation::Morpho {
            protocol_label,
            market_id,
            market_params,
            borrower,
            borrower_hex,
            borrow_shares_raw,
            collateral_raw,
            collateral_human,
            loan_symbol,
            loan_decimals,
            loan_px_usd,
            debt_usd,
            health_factor,
            est_net_profit_usd,
            ..
        } = item
        else {
            return Ok(());
        };
        let market_id_hex = Some(format!("0x{}", hex::encode(market_id)));

        let plan = plan_morpho_tiered_routes_with_hf(
            market_params.collateral_token,
            market_params.loan_token,
            *borrow_shares_raw,
            *collateral_raw,
            *collateral_human,
            *debt_usd,
            *health_factor,
            pools,
            pool_states,
        );
        if plan.routable.is_empty() {
            let reason = plan.rejected_reasons.join(", ");
            warn!(
                protocol = %protocol_label,
                borrower = %borrower_hex,
                hf = format!("{:.4}", health_factor),
                debt_usd = format!("{:.2}", debt_usd),
                rejected = %reason,
                "[LIQ_NO_ROUTE] no routable DEX swap tier for Morpho collateral->loan pair"
            );
            append_exec_jsonl(
                &self.exec_log_path,
                &json!({
                    "kind": "sim_attempt",
                    "ts_ms": chrono::Utc::now().timestamp_millis(),
                    "chain_id": self.chain_id,
                    "block": block_number,
                    "trigger_source": trigger_source,
                    "protocol": protocol_label,
                    "market_id": market_id_hex,
                    "borrower": borrower_hex,
                    "health_factor": health_factor,
                    "debt_usd": debt_usd,
                    "outcome": "no_route",
                    "detect_to_sim_ms": (detect_t0.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
                    "pool_sync_ms": (pool_sync_ms * 10.0).round() / 10.0,
                    "error": reason,
                }),
            );
            return Ok(());
        }
        if !plan.rejected_reasons.is_empty() {
            info!(
                protocol = %protocol_label,
                borrower = %borrower_hex,
                debt_usd = format!("{:.0}", debt_usd),
                routable_tiers = plan.routable.len(),
                rejected_tiers = %plan.rejected_reasons.join(", "),
                "[LIQ_TIER_FILTER] skipped depth-exceeding whale tiers, simulating smaller tiers"
            );
        }

        let Some(liq_addr) = self.liquidator_contract else {
            let detect_ms = detect_t0.elapsed().as_secs_f64() * 1000.0;
            info!(
                block = block_number,
                trigger = trigger_source,
                protocol = %protocol_label,
                borrower = %borrower_hex,
                hf = format!("{:.4}", health_factor),
                debt_usd = format!("{:.2}", debt_usd),
                est_profit_usd = format!("{:.2}", est_net_profit_usd),
                best_route = %plan.routable[0].route.route_desc,
                best_tier = %plan.routable[0].label,
                detect_ms = format!("{:.1}", detect_ms),
                "[LIQ_ROUTE_READY] liquidator contract not deployed yet (dry shadow telemetry)"
            );
            append_exec_jsonl(
                &self.exec_log_path,
                &json!({
                    "kind": "sim_attempt",
                    "ts_ms": chrono::Utc::now().timestamp_millis(),
                    "chain_id": self.chain_id,
                    "block": block_number,
                    "trigger_source": trigger_source,
                    "protocol": protocol_label,
                    "market_id": market_id_hex,
                    "borrower": borrower_hex,
                    "health_factor": health_factor,
                    "debt_usd": debt_usd,
                    "outcome": "route_ready_shadow",
                    "route": plan.routable[0].route.route_desc,
                    "tier": plan.routable[0].label,
                    "est_repay_usd": (plan.routable[0].target_usd * 100.0).round() / 100.0,
                    "sim_profit_usd": (est_net_profit_usd * 100.0).round() / 100.0,
                    "detect_to_sim_ms": (detect_ms * 10.0).round() / 10.0,
                    "pool_sync_ms": (pool_sync_ms * 10.0).round() / 10.0,
                }),
            );
            return Ok(());
        };

        // Build exact-profit minimum threshold in loanToken raw units
        let min_profit_raw = usd_to_raw_u128(self.cfg.min_net_profit_usd, *loan_px_usd, *loan_decimals);

        let mut candidates: Vec<(Vec<u8>, String, String, f64)> = Vec::with_capacity(plan.routable.len());
        for t in &plan.routable {
            let cd = encode_liquidate_morpho(
                market_params,
                borrower,
                t.seized_assets,
                t.repaid_shares,
                &t.route.steps,
                min_profit_raw,
            );
            candidates.push((
                cd,
                t.route.route_desc.clone(),
                t.label.clone(),
                t.target_usd,
            ));
        }

        self.simulate_and_maybe_execute(
            rpc,
            block_number,
            basefee_wei,
            usd_prices,
            liq_addr,
            protocol_label,
            market_id_hex,
            borrower_hex,
            *health_factor,
            *debt_usd,
            loan_symbol,
            *loan_decimals,
            *loan_px_usd,
            self.cfg.gas_limit_morpho,
            &candidates,
            item.identity().0,
            detect_t0,
            pool_sync_ms,
            trigger_source,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn process_aave(
        &mut self,
        rpc: &EvmRpcClient,
        block_number: u64,
        basefee_wei: u64,
        pools: &[ResolvedPool],
        pool_states: &HashMap<usize, PoolState>,
        usd_prices: &HashMap<String, f64>,
        item: &ActionableLiquidation,
        detect_t0: Instant,
        pool_sync_ms: f64,
        trigger_source: &str,
    ) -> Result<()> {
        let ActionableLiquidation::Aave {
            protocol_name,
            pool_addr,
            borrower,
            borrower_hex,
            debt_usd,
            health_factor,
            close_factor,
            est_net_profit_usd,
            ..
        } = item
        else {
            return Ok(());
        };

        self.ensure_aave_reserves_loaded(rpc, *pool_addr).await?;
        let Some(reserves) = self.aave_reserves.get(pool_addr).cloned() else {
            return Ok(());
        };
        if reserves.is_empty() {
            return Ok(());
        }

        // Single Multicall3: userConfiguration + borrower aToken + variableDebtToken balances + optional Morpho flashloan liquidity
        let has_morpho = self.morpho_addr.is_some();
        let stride = if has_morpho { 3 } else { 2 };
        let mut calls = Vec::with_capacity(1 + reserves.len() * stride);
        calls.push(Call3 {
            target: *pool_addr,
            allow_failure: true,
            call_data: encode_aave_get_user_configuration(borrower),
        });
        for r in &reserves {
            calls.push(Call3 {
                target: r.a_token,
                allow_failure: true,
                call_data: encode_balance_of(borrower),
            });
            calls.push(Call3 {
                target: r.variable_debt_token,
                allow_failure: true,
                call_data: encode_balance_of(borrower),
            });
            if let Some(m_addr) = self.morpho_addr {
                calls.push(Call3 {
                    target: r.asset,
                    allow_failure: true,
                    call_data: encode_balance_of(&m_addr),
                });
            }
        }
        let (results, _) = rpc.multicall3_aggregate3(&calls).await?;
        let user_cfg_word: Option<&[u8]> = if results[0].success && results[0].return_data.len() >= 32 {
            Some(&results[0].return_data)
        } else {
            None
        };

        let mut coll_list: Vec<(&AaveReserveMeta, u128, f64, f64)> = Vec::new();
        let mut debt_list: Vec<(&AaveReserveMeta, u128, f64, f64, u128)> = Vec::new();

        for (i, r) in reserves.iter().enumerate() {
            let base = 1 + i * stride;
            let a_res = &results[base];
            let d_res = &results[base + 1];
            let m_bal = if has_morpho {
                let m_res = &results[base + 2];
                if m_res.success && m_res.return_data.len() >= 32 {
                    read_u128_word(&m_res.return_data, 0).unwrap_or(0)
                } else {
                    0
                }
            } else {
                0
            };

            let px = self.resolve_token_usd_price(&r.symbol, r.is_stable, usd_prices);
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

        // Pick best (collateral, debt) pair using tiered routing (so $1M+ whales are NEVER rejected
        // by full-size 15% slippage pre-filtering before partial debt tiers are tried!)
        let mut chosen: Option<(&AaveReserveMeta, &AaveReserveMeta, AaveTierPlan)> = None;
        let mut all_rejected: Vec<String> = Vec::new();
        for &(c_meta, _c_raw, c_human, c_usd) in &coll_list {
            for &(d_meta, d_raw, _d_human, d_usd, morpho_bal) in &debt_list {
                let plan = plan_aave_tiered_routes(
                    c_meta.asset,
                    d_meta.asset,
                    c_human,
                    c_usd,
                    d_raw,
                    d_usd,
                    *close_factor,
                    c_meta.liq_bonus_bps,
                    morpho_bal,
                    pools,
                    pool_states,
                );
                if !plan.routable.is_empty() {
                    chosen = Some((c_meta, d_meta, plan));
                    break;
                }
                all_rejected.push(format!(
                    "{}/{}:[{}]",
                    c_meta.symbol,
                    d_meta.symbol,
                    plan.rejected_reasons.join(";")
                ));
            }
            if chosen.is_some() {
                break;
            }
        }

        let Some((c_meta, d_meta, plan)) = chosen else {
            let reason = all_rejected.join(" | ");
            warn!(
                protocol = %protocol_name,
                borrower = %borrower_hex,
                hf = format!("{:.4}", health_factor),
                coll_count = coll_list.len(),
                debt_count = debt_list.len(),
                rejected = %reason,
                "[LIQ_NO_ROUTE] no routable Aave V3 (collateral, debt) tier found"
            );
            append_exec_jsonl(
                &self.exec_log_path,
                &json!({
                    "kind": "sim_attempt",
                    "ts_ms": chrono::Utc::now().timestamp_millis(),
                    "chain_id": self.chain_id,
                    "block": block_number,
                    "trigger_source": trigger_source,
                    "protocol": protocol_name,
                    "market_id": serde_json::Value::Null,
                    "borrower": borrower_hex,
                    "health_factor": health_factor,
                    "debt_usd": debt_usd,
                    "outcome": "no_route",
                    "detect_to_sim_ms": (detect_t0.elapsed().as_secs_f64() * 1000.0 * 10.0).round() / 10.0,
                    "pool_sync_ms": (pool_sync_ms * 10.0).round() / 10.0,
                    "error": reason,
                }),
            );
            return Ok(());
        };
        if !plan.rejected_reasons.is_empty() {
            info!(
                protocol = %protocol_name,
                pair = format!("{}/{}", c_meta.symbol, d_meta.symbol),
                borrower = %borrower_hex,
                routable_tiers = plan.routable.len(),
                rejected_tiers = %plan.rejected_reasons.join(", "),
                "[LIQ_TIER_FILTER] skipped depth-exceeding Aave whale tiers, simulating smaller tiers"
            );
        }

        let d_px = self.resolve_token_usd_price(&d_meta.symbol, d_meta.is_stable, usd_prices);
        let proto_pair = format!("{}({}/{})", protocol_name, c_meta.symbol, d_meta.symbol);
        let Some(liq_addr) = self.liquidator_contract else {
            let detect_ms = detect_t0.elapsed().as_secs_f64() * 1000.0;
            info!(
                block = block_number,
                trigger = trigger_source,
                protocol = %proto_pair,
                borrower = %borrower_hex,
                hf = format!("{:.4}", health_factor),
                debt_usd = format!("{:.2}", debt_usd),
                best_tier = %plan.routable[0].label,
                best_tier_usd = format!("{:.0}", plan.routable[0].target_usd),
                est_profit_usd = format!("{:.2}", est_net_profit_usd),
                best_route = %plan.routable[0].route.route_desc,
                detect_ms = format!("{:.1}", detect_ms),
                "[LIQ_ROUTE_READY] liquidator contract not deployed yet (dry shadow telemetry)"
            );
            append_exec_jsonl(
                &self.exec_log_path,
                &json!({
                    "kind": "sim_attempt",
                    "ts_ms": chrono::Utc::now().timestamp_millis(),
                    "chain_id": self.chain_id,
                    "block": block_number,
                    "trigger_source": trigger_source,
                    "protocol": proto_pair,
                    "market_id": serde_json::Value::Null,
                    "borrower": borrower_hex,
                    "health_factor": health_factor,
                    "debt_usd": debt_usd,
                    "outcome": "route_ready_shadow",
                    "route": plan.routable[0].route.route_desc,
                    "tier": plan.routable[0].label,
                    "est_repay_usd": (plan.routable[0].target_usd * 100.0).round() / 100.0,
                    "sim_profit_usd": (est_net_profit_usd * 100.0).round() / 100.0,
                    "detect_to_sim_ms": (detect_ms * 10.0).round() / 10.0,
                    "pool_sync_ms": (pool_sync_ms * 10.0).round() / 10.0,
                }),
            );
            return Ok(());
        };

        let min_profit_raw = usd_to_raw_u128(self.cfg.min_net_profit_usd, d_px, d_meta.decimals);

        let mut candidates: Vec<(Vec<u8>, String, String, f64)> = Vec::with_capacity(plan.routable.len());
        for t in &plan.routable {
            let cd = encode_liquidate_aave(
                &c_meta.asset,
                &d_meta.asset,
                borrower,
                t.debt_to_cover,
                t.use_morpho_fl,
                &t.route.steps,
                min_profit_raw,
            );
            candidates.push((
                cd,
                t.route.route_desc.clone(),
                t.label.clone(),
                t.target_usd,
            ));
        }

        self.simulate_and_maybe_execute(
            rpc,
            block_number,
            basefee_wei,
            usd_prices,
            liq_addr,
            &proto_pair,
            None,
            borrower_hex,
            *health_factor,
            *debt_usd,
            &d_meta.symbol,
            d_meta.decimals,
            d_px,
            self.cfg.gas_limit_aave,
            &candidates,
            item.identity().0,
            detect_t0,
            pool_sync_ms,
            trigger_source,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn simulate_and_maybe_execute(
        &mut self,
        rpc: &EvmRpcClient,
        block_number: u64,
        basefee_wei: u64,
        usd_prices: &HashMap<String, f64>,
        liq_addr: [u8; 20],
        protocol_label: &str,
        market_id_hex: Option<String>,
        borrower_hex: &str,
        health_factor: f64,
        debt_usd: f64,
        profit_symbol: &str,
        profit_decimals: u8,
        profit_px_usd: f64,
        gas_limit: u64,
        candidates: &[(Vec<u8>, String, String, f64)],
        key: PositionKey,
        detect_t0: Instant,
        pool_sync_ms: f64,
        trigger_source: &str,
    ) -> Result<()> {
        let liq_hex = format_address(&liq_addr);
        let from_hex = self.owner_addr.map(|a| format_address(&a));

        // Dispatch all pre-flight eth_call simulations AND (when live-armed) pending nonce lookup
        // in parallel (~20ms single RTT instead of ~120ms sequential!).
        let sim_futs: Vec<_> = candidates
            .iter()
            .map(|(cd, route, tier, repay_usd)| {
                let from_ref = from_hex.as_deref();
                let liq_ref = liq_hex.as_str();
                async move {
                    (
                        rpc.eth_call_with_gas(from_ref, liq_ref, cd, Some(gas_limit)).await,
                        cd,
                        route,
                        tier,
                        *repay_usd,
                    )
                }
            })
            .collect();

        let owner_for_nonce = if self.is_live_armed() {
            self.signer.as_ref().map(|s| s.address_hex())
        } else {
            None
        };
        let nonce_fut = async {
            if let Some(ref ohex) = owner_for_nonce {
                Some(rpc.eth_get_transaction_count(ohex, "pending").await)
            } else {
                None
            }
        };

        let (sim_results, prefetched_nonce_res) = tokio::join!(join_all(sim_futs), nonce_fut);
        let detect_to_sim_ms = detect_t0.elapsed().as_secs_f64() * 1000.0;

        let mut best: Option<(u128, Vec<u8>, String, String, f64, f64)> = None;
        let mut last_err = String::new();

        for (res, cd, route, tier, repay_usd) in sim_results {
            match res {
                Ok((ret, sim_ms)) => {
                    if ret.len() >= 32 {
                        let profit_raw = read_u128_word(&ret, 0).unwrap_or(0);
                        if profit_raw > 0
                            && best
                                .as_ref()
                                .map(|(bp, _, _, _, _, _)| profit_raw > *bp)
                                .unwrap_or(true)
                        {
                            best = Some((
                                profit_raw,
                                cd.clone(),
                                route.clone(),
                                tier.clone(),
                                repay_usd,
                                sim_ms,
                            ));
                        }
                    }
                }
                Err(e) => {
                    last_err = format!("{:#}", e);
                }
            }
        }

        let now_ms = chrono::Utc::now().timestamp_millis();
        let intent_bucket = now_ms / 60_000;
        let intent_key = format!(
            "{}:{}:{}:{}",
            protocol_label,
            market_id_hex.as_deref().unwrap_or("-"),
            borrower_hex,
            intent_bucket
        );

        let Some((profit_raw, best_cd, best_route, best_tier, best_repay_usd, sim_ms)) = best else {
            info!(
                block = block_number,
                trigger = trigger_source,
                protocol = %protocol_label,
                borrower = %borrower_hex,
                hf = format!("{:.4}", health_factor),
                candidates = candidates.len(),
                pool_sync_ms = format!("{:.1}", pool_sync_ms),
                total_ms = format!("{:.1}", detect_to_sim_ms),
                reason = %last_err,
                "[LIQ_SIM_REVERT] pre-flight eth_call rejected (0 gas spent)"
            );
            append_exec_jsonl(
                &self.exec_log_path,
                &json!({
                    "kind": "sim_attempt",
                    "ts_ms": now_ms,
                    "chain_id": self.chain_id,
                    "block": block_number,
                    "trigger_source": trigger_source,
                    "protocol": protocol_label,
                    "market_id": market_id_hex,
                    "borrower": borrower_hex,
                    "health_factor": health_factor,
                    "debt_usd": debt_usd,
                    "outcome": "sim_revert",
                    "candidates": candidates.len(),
                    "detect_to_sim_ms": (detect_to_sim_ms * 10.0).round() / 10.0,
                    "pool_sync_ms": (pool_sync_ms * 10.0).round() / 10.0,
                    "intent_key": intent_key,
                    "error": &last_err[..last_err.len().min(200)],
                }),
            );
            return Ok(());
        };

        let best_desc = format!("{} [{} ~${:.0}]", best_route, best_tier, best_repay_usd);
        let scale = 10f64.powi(profit_decimals as i32);
        let profit_human = (profit_raw as f64) / scale;
        let profit_usd = profit_human * profit_px_usd;
        let native_usd = resolve_native_gas_usd_price(&self.native_token_symbol, usd_prices);

        let Some(gas_bid) =
            compute_dynamic_gas_bid(profit_usd, basefee_wei, gas_limit, native_usd, &self.cfg)
        else {
            info!(
                block = block_number,
                trigger = trigger_source,
                protocol = %protocol_label,
                borrower = %borrower_hex,
                profit_usd = format!("{:.2}", profit_usd),
                route = %best_desc,
                "[LIQ_SIM_SKIP_GAS] simulated profit below net-of-gas threshold"
            );
            append_exec_jsonl(
                &self.exec_log_path,
                &json!({
                    "kind": "sim_attempt",
                    "ts_ms": now_ms,
                    "chain_id": self.chain_id,
                    "block": block_number,
                    "trigger_source": trigger_source,
                    "protocol": protocol_label,
                    "market_id": market_id_hex,
                    "borrower": borrower_hex,
                    "health_factor": health_factor,
                    "debt_usd": debt_usd,
                    "outcome": "sim_skip_gas",
                    "route": best_route,
                    "tier": best_tier,
                    "est_repay_usd": (best_repay_usd * 100.0).round() / 100.0,
                    "sim_profit_usd": (profit_usd * 100.0).round() / 100.0,
                    "basefee_gwei": (basefee_wei as f64) / 1e9,
                    "detect_to_sim_ms": (detect_to_sim_ms * 10.0).round() / 10.0,
                    "pool_sync_ms": (pool_sync_ms * 10.0).round() / 10.0,
                    "sim_ms": (sim_ms * 10.0).round() / 10.0,
                    "intent_key": intent_key,
                }),
            );
            return Ok(());
        };

        if !self.is_live_armed() {
            info!(
                block = block_number,
                trigger = trigger_source,
                protocol = %protocol_label,
                borrower = %borrower_hex,
                hf = format!("{:.4}", health_factor),
                debt_usd = format!("{:.2}", debt_usd),
                sim_profit = format!("{:.4} {} (${:.2})", profit_human, profit_symbol, profit_usd),
                net_after_gas_usd = format!("{:.2}", gas_bid.net_after_gas_usd),
                tip_gwei = format!("{:.3}", gas_bid.priority_fee_wei as f64 / 1e9),
                est_gas_usd = format!("{:.4}", gas_bid.est_gas_usd),
                pool_sync_ms = format!("{:.1}", pool_sync_ms),
                sim_ms = format!("{:.1}", sim_ms),
                total_ms = format!("{:.1}", detect_to_sim_ms),
                route = %best_desc,
                "[LIQ_SIM_OK] DRY-RUN passed atomic eth_call (0 gas spent)"
            );
            append_exec_jsonl(
                &self.exec_log_path,
                &json!({
                    "kind": "sim_attempt",
                    "ts_ms": now_ms,
                    "chain_id": self.chain_id,
                    "block": block_number,
                    "trigger_source": trigger_source,
                    "protocol": protocol_label,
                    "market_id": market_id_hex,
                    "borrower": borrower_hex,
                    "health_factor": health_factor,
                    "debt_usd": debt_usd,
                    "outcome": "sim_ok_dry",
                    "route": best_route,
                    "tier": best_tier,
                    "est_repay_usd": (best_repay_usd * 100.0).round() / 100.0,
                    "sim_profit_usd": (profit_usd * 100.0).round() / 100.0,
                    "est_gas_usd": (gas_bid.est_gas_usd * 10000.0).round() / 10000.0,
                    "net_after_gas_usd": (gas_bid.net_after_gas_usd * 100.0).round() / 100.0,
                    "tip_gwei": (gas_bid.priority_fee_wei as f64) / 1e9,
                    "basefee_gwei": (basefee_wei as f64) / 1e9,
                    "detect_to_sim_ms": (detect_to_sim_ms * 10.0).round() / 10.0,
                    "pool_sync_ms": (pool_sync_ms * 10.0).round() / 10.0,
                    "sim_ms": (sim_ms * 10.0).round() / 10.0,
                    "intent_key": intent_key,
                }),
            );
            return Ok(());
        }

        // Rolling 60-second rate limiter before broadcasting any real tx
        let now = Instant::now();
        while let Some(&front) = self.recent_txs.front() {
            if now.duration_since(front) >= Duration::from_secs(60) {
                self.recent_txs.pop_front();
            } else {
                break;
            }
        }
        if self.recent_txs.len() >= self.cfg.max_tx_per_minute {
            warn!(
                max_tx_per_minute = self.cfg.max_tx_per_minute,
                "[LIQ_RATE_LIMITED] skipping live tx broadcast"
            );
            append_exec_jsonl(
                &self.exec_log_path,
                &json!({
                    "kind": "sim_attempt",
                    "ts_ms": now_ms,
                    "chain_id": self.chain_id,
                    "block": block_number,
                    "trigger_source": trigger_source,
                    "protocol": protocol_label,
                    "market_id": market_id_hex,
                    "borrower": borrower_hex,
                    "health_factor": health_factor,
                    "debt_usd": debt_usd,
                    "outcome": "rate_limited",
                    "route": best_route,
                    "tier": best_tier,
                    "est_repay_usd": (best_repay_usd * 100.0).round() / 100.0,
                    "sim_profit_usd": (profit_usd * 100.0).round() / 100.0,
                    "net_after_gas_usd": (gas_bid.net_after_gas_usd * 100.0).round() / 100.0,
                    "detect_to_sim_ms": (detect_to_sim_ms * 10.0).round() / 10.0,
                    "intent_key": intent_key,
                }),
            );
            return Ok(());
        }

        let Some(signer) = self.signer.as_ref() else {
            return Ok(());
        };
        let owner_hex = signer.address_hex();
        let nonce = match prefetched_nonce_res {
            Some(Ok(n)) => n,
            _ => rpc.eth_get_transaction_count(&owner_hex, "pending").await?,
        };
        let tx = Eip1559Tx {
            chain_id: self.chain_id,
            nonce,
            max_priority_fee_per_gas: gas_bid.priority_fee_wei,
            max_fee_per_gas: gas_bid.max_fee_wei,
            gas_limit,
            to: liq_addr,
            value: 0,
            data: best_cd,
        };
        let signed = signer.sign_eip1559(&tx)?;
        let send_t0 = Instant::now();
        let tx_hash = rpc.eth_send_raw_transaction(&signed.raw_tx).await?;
        let send_ms = send_t0.elapsed().as_secs_f64() * 1000.0;
        let total_to_send_ms = detect_t0.elapsed().as_secs_f64() * 1000.0;
        self.attempts.entry(key).or_default().pending_hash = Some(tx_hash.clone());
        self.recent_txs.push_back(Instant::now());

        info!(
            chain = %self.chain_name,
            block = block_number,
            trigger = trigger_source,
            tx_hash = %tx_hash,
            nonce = nonce,
            protocol = %protocol_label,
            borrower = %borrower_hex,
            sim_profit = format!("{:.4} {} (${:.2})", profit_human, profit_symbol, profit_usd),
            tip_gwei = format!("{:.3}", gas_bid.priority_fee_wei as f64 / 1e9),
            max_fee_gwei = format!("{:.3}", gas_bid.max_fee_wei as f64 / 1e9),
            pool_sync_ms = format!("{:.1}", pool_sync_ms),
            sim_ms = format!("{:.1}", sim_ms),
            send_ms = format!("{:.1}", send_ms),
            total_to_send_ms = format!("{:.1}", total_to_send_ms),
            route = %best_desc,
            "[LIQ_TX_SENT] atomic liquidation tx broadcast"
        );
        append_exec_jsonl(
            &self.exec_log_path,
            &json!({
                "kind": "sim_attempt",
                "ts_ms": chrono::Utc::now().timestamp_millis(),
                "chain_id": self.chain_id,
                "block": block_number,
                "trigger_source": trigger_source,
                "protocol": protocol_label,
                "market_id": market_id_hex,
                "borrower": borrower_hex,
                "health_factor": health_factor,
                "debt_usd": debt_usd,
                "outcome": "tx_sent",
                "tx_hash": tx_hash.to_lowercase(),
                "nonce": nonce,
                "route": best_route,
                "tier": best_tier,
                "est_repay_usd": (best_repay_usd * 100.0).round() / 100.0,
                "sim_profit_usd": (profit_usd * 100.0).round() / 100.0,
                "est_gas_usd": (gas_bid.est_gas_usd * 10000.0).round() / 10000.0,
                "net_after_gas_usd": (gas_bid.net_after_gas_usd * 100.0).round() / 100.0,
                "tip_gwei": (gas_bid.priority_fee_wei as f64) / 1e9,
                "basefee_gwei": (basefee_wei as f64) / 1e9,
                "detect_to_sim_ms": (detect_to_sim_ms * 10.0).round() / 10.0,
                "pool_sync_ms": (pool_sync_ms * 10.0).round() / 10.0,
                "sim_ms": (sim_ms * 10.0).round() / 10.0,
                "send_ms": (send_ms * 10.0).round() / 10.0,
                "total_to_send_ms": (total_to_send_ms * 10.0).round() / 10.0,
                "intent_key": intent_key,
            }),
        );

        // Spawn non-blocking receipt watcher + durable receipt PnL accounting + optional Telegram alert
        let rpc_clone = rpc.clone();
        let exec_log_path = self.exec_log_path.clone();
        let chain_id = self.chain_id;
        let tg_script = self.cfg.telegram_notify_script.clone();
        let chain_owned = self.chain_name.clone();
        let native_sym = self.native_token_symbol.clone();
        let label_owned = protocol_label.to_string();
        let borrower_owned = borrower_hex.to_string();
        let profit_desc = format!("{:.4} {} (${:.2})", profit_human, profit_symbol, profit_usd);
        let liq_hex_owned = liq_hex.clone();
        let trigger_owned = trigger_source.to_string();
        tokio::spawn(async move {
            for _ in 0..30 {
                tokio::time::sleep(Duration::from_secs(1)).await;
                match rpc_clone.eth_get_transaction_receipt(&tx_hash).await {
                    Ok(Some(receipt)) => {
                        let status = receipt
                            .get("status")
                            .and_then(|v| v.as_str())
                            .unwrap_or("0x0");
                        let ok = status == "0x1";
                        let rcpt_blk = receipt
                            .get("blockNumber")
                            .and_then(|v| v.as_str())
                            .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
                            .unwrap_or(0);
                        let tx_index = receipt
                            .get("transactionIndex")
                            .and_then(|v| v.as_str())
                            .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
                            .unwrap_or(0);
                        let gas_used = receipt
                            .get("gasUsed")
                            .and_then(|v| v.as_str())
                            .and_then(|s| u64::from_str_radix(s.trim_start_matches("0x"), 16).ok())
                            .unwrap_or(0);
                        let eff_px = receipt
                            .get("effectiveGasPrice")
                            .and_then(|v| v.as_str())
                            .and_then(|s| u128::from_str_radix(s.trim_start_matches("0x"), 16).ok())
                            .unwrap_or(0);
                        let l1_fee_wei = receipt
                            .get("l1Fee")
                            .and_then(|v| v.as_str())
                            .and_then(|s| u128::from_str_radix(s.trim_start_matches("0x"), 16).ok())
                            .unwrap_or(0);
                        let exec_fee_native = ((gas_used as f64) * (eff_px as f64)) / 1e18;
                        let l1_fee_native = (l1_fee_wei as f64) / 1e18;
                        let exec_fee_usd = exec_fee_native * native_usd;
                        let l1_fee_usd = l1_fee_native * native_usd;
                        let total_fee_usd = exec_fee_usd + l1_fee_usd;
                        let realized_profit_usd = if ok {
                            parse_realized_profit_from_receipt(&receipt, &liq_hex_owned)
                                .map(|raw| ((raw as f64) / scale) * profit_px_usd)
                                .unwrap_or(profit_usd)
                        } else {
                            0.0
                        };
                        let net_pnl_usd = realized_profit_usd - total_fee_usd;
                        let confirm_ms = send_t0.elapsed().as_millis() as u64;
                        let e2e_ms = detect_t0.elapsed().as_millis() as u64;

                        append_exec_jsonl(
                            &exec_log_path,
                            &json!({
                                "kind": "tx_receipt",
                                "ts_ms": chrono::Utc::now().timestamp_millis(),
                                "chain_id": chain_id,
                                "tx_hash": tx_hash.to_lowercase(),
                                "intent_key": intent_key,
                                "trigger_source": trigger_owned,
                                "protocol": label_owned,
                                "market_id": market_id_hex,
                                "borrower": borrower_owned,
                                "status": if ok { "success" } else { "reverted" },
                                "receipt_block": rcpt_blk,
                                "tx_index": tx_index,
                                "gas_used": gas_used,
                                "effective_gas_price_wei": eff_px.to_string(),
                                "l1_fee_wei": l1_fee_wei.to_string(),
                                "exec_fee_native": exec_fee_native,
                                "l1_fee_native": l1_fee_native,
                                "exec_fee_usd": (exec_fee_usd * 10000.0).round() / 10000.0,
                                "l1_fee_usd": (l1_fee_usd * 10000.0).round() / 10000.0,
                                "total_fee_usd": (total_fee_usd * 10000.0).round() / 10000.0,
                                "realized_profit_usd": (realized_profit_usd * 10000.0).round() / 10000.0,
                                "net_pnl_usd": (net_pnl_usd * 10000.0).round() / 10000.0,
                                "confirm_ms": confirm_ms,
                                "e2e_ms": e2e_ms,
                            }),
                        );

                        if ok {
                            info!(
                                chain = %chain_owned,
                                tx_hash = %tx_hash,
                                protocol = %label_owned,
                                borrower = %borrower_owned,
                                sim_profit = %profit_desc,
                                realized_usd = format!("${:.2}", realized_profit_usd),
                                gas_used = gas_used,
                                exec_fee_usd = format!("${:.4}", exec_fee_usd),
                                l1_fee_usd = format!("${:.4}", l1_fee_usd),
                                net_pnl_usd = format!("${:.2}", net_pnl_usd),
                                confirm_ms = confirm_ms,
                                e2e_ms = e2e_ms,
                                "[LIQ_TX_CONFIRMED] SUCCESS!"
                            );
                        } else {
                            warn!(
                                chain = %chain_owned,
                                tx_hash = %tx_hash,
                                protocol = %label_owned,
                                confirm_ms = confirm_ms,
                                e2e_ms = e2e_ms,
                                borrower = %borrower_owned,
                                gas_used = gas_used,
                                exec_fee_usd = format!("${:.4}", exec_fee_usd),
                                l1_fee_usd = format!("${:.4}", l1_fee_usd),
                                "[LIQ_TX_CONFIRMED] REVERTED on-chain (likely raced)"
                            );
                        }
                        if !tg_script.trim().is_empty() {
                            let icon = if ok { "✅ 清算成交" } else { "⚠️ 清算竞拍回滚" };
                            let msg = format!(
                                "⚡ {} Liquidator {}\n协议: {}\n账户: {}\n实收毛利: ${:.2} (模拟: {})\n执行费: ${:.4} · L1费: ${:.4} · 净收益: ${:+.2}\nGas: {} ({:.6} {})\nTx: {}",
                                chain_owned, icon, label_owned, borrower_owned, realized_profit_usd, profit_desc,
                                exec_fee_usd, l1_fee_usd, net_pnl_usd, gas_used, exec_fee_native + l1_fee_native, native_sym, tx_hash
                            );
                            send_telegram_stdin(&tg_script, &msg).await;
                        }
                        return;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        error!(tx_hash = %tx_hash, "receipt poll error: {:#}", e);
                    }
                }
            }
            append_exec_jsonl(
                &exec_log_path,
                &json!({
                    "kind": "tx_receipt",
                    "ts_ms": chrono::Utc::now().timestamp_millis(),
                    "chain_id": chain_id,
                    "tx_hash": tx_hash.to_lowercase(),
                    "intent_key": intent_key,
                    "trigger_source": trigger_owned,
                    "protocol": label_owned,
                    "market_id": market_id_hex,
                    "borrower": borrower_owned,
                    "status": "timeout",
                    "confirm_ms": send_t0.elapsed().as_millis() as u64,
                    "e2e_ms": detect_t0.elapsed().as_millis() as u64,
                }),
            );
            warn!(tx_hash = %tx_hash, "[LIQ_TX_TIMEOUT] no receipt after 30s");
        });

        Ok(())
    }

    async fn ensure_aave_reserves_loaded(
        &mut self,
        rpc: &EvmRpcClient,
        pool_addr: [u8; 20],
    ) -> Result<()> {
        if self.aave_reserves.contains_key(&pool_addr) {
            return Ok(());
        }
        let pool_hex = format_address(&pool_addr);
        let (raw, _) = rpc.eth_call(&pool_hex, &SEL_AAVE_GET_RESERVES_LIST).await?;
        let assets = decode_address_array(&raw)?;
        if assets.is_empty() {
            return Ok(());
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
        let (results, _) = rpc.multicall3_aggregate3(&calls).await?;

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
            metas.push(AaveReserveMeta {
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
        info!(
            pool = %pool_hex,
            reserves = metas.len(),
            "loaded Aave V3 reserve metadata for liquidation pair discovery"
        );
        self.aave_reserves.insert(pool_addr, metas);
        Ok(())
    }

    fn resolve_token_usd_price(
        &self,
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
        if u.contains("VVV") {
            return usd_prices.get("VVV").copied().unwrap_or(0.0);
        }
        if u.contains("AAVE") {
            return usd_prices.get("AAVE").copied().unwrap_or(0.0);
        }
        if u.contains("ADA") {
            return usd_prices
                .get("cbADA")
                .or_else(|| usd_prices.get("ADA"))
                .copied()
                .unwrap_or(0.0);
        }
        if u.contains("POL") || u.contains("MATIC") {
            return usd_prices
                .get("WPOL")
                .or_else(|| usd_prices.get("POL"))
                .or_else(|| usd_prices.get("WMATIC"))
                .or_else(|| usd_prices.get("MATIC"))
                .copied()
                .unwrap_or(0.0);
        }
        if u.contains("AVAX") {
            return usd_prices
                .get("WAVAX")
                .or_else(|| usd_prices.get("AVAX"))
                .copied()
                .unwrap_or(0.0);
        }
        if u == "ARB" {
            return usd_prices.get("ARB").copied().unwrap_or(0.0);
        }
        0.0
    }
}

/// Resolves the chain native gas token USD price without falsely clamping sub-$1 tokens (POL/S) to $1.0
/// or falling back to HYPE on non-HyperEVM chains.
pub fn resolve_native_gas_usd_price(
    native_token_symbol: &str,
    usd_prices: &HashMap<String, f64>,
) -> f64 {
    if let Some(&px) = usd_prices.get(native_token_symbol) {
        if px > 0.0 && px.is_finite() {
            return px.max(0.01);
        }
    }
    let u = native_token_symbol.trim().to_uppercase();
    let (looked_up, fallback) = if u.contains("ETH") {
        (
            usd_prices.get("WETH").or_else(|| usd_prices.get("ETH")).copied(),
            3400.0,
        )
    } else if u.contains("POL") || u.contains("MATIC") {
        (
            usd_prices
                .get("WPOL")
                .or_else(|| usd_prices.get("POL"))
                .or_else(|| usd_prices.get("WMATIC"))
                .or_else(|| usd_prices.get("MATIC"))
                .copied(),
            0.35,
        )
    } else if u.contains("AVAX") {
        (
            usd_prices.get("WAVAX").or_else(|| usd_prices.get("AVAX")).copied(),
            25.0,
        )
    } else if u.contains("HYPE") {
        (
            usd_prices.get("WHYPE").or_else(|| usd_prices.get("HYPE")).copied(),
            50.0,
        )
    } else if u == "S" || u == "WS" || u.contains("SONIC") {
        (
            usd_prices.get("WS").or_else(|| usd_prices.get("S")).copied(),
            0.40,
        )
    } else {
        (None, 1.0)
    };
    looked_up
        .filter(|p| *p > 0.0 && p.is_finite())
        .unwrap_or(fallback)
        .max(0.01)
}

fn append_exec_jsonl(path: &Path, val: &serde_json::Value) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(line) = serde_json::to_string(val) {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{}", line);
            let _ = f.flush();
        }
    }
}

fn parse_realized_profit_from_receipt(receipt: &serde_json::Value, liq_hex: &str) -> Option<u128> {
    let logs = receipt.get("logs")?.as_array()?;
    for lg in logs {
        let addr = lg.get("address").and_then(|v| v.as_str()).unwrap_or("");
        if !addr.eq_ignore_ascii_case(liq_hex) {
            continue;
        }
        let t0 = lg
            .get("topics")
            .and_then(|v| v.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !t0.eq_ignore_ascii_case(TOPIC_LIQ_EXECUTED) {
            continue;
        }
        let data_hex = lg.get("data").and_then(|v| v.as_str()).unwrap_or("");
        let data = hex::decode(data_hex.trim_start_matches("0x")).ok()?;
        if data.len() >= 160 {
            return read_u128_word(&data, 128).ok();
        }
    }
    None
}

fn usd_to_raw_u128(usd: f64, token_px_usd: f64, decimals: u8) -> u128 {
    if !usd.is_finite() || usd <= 0.0 || !token_px_usd.is_finite() || token_px_usd <= 0.0 {
        return 1;
    }
    let tokens = usd / token_px_usd;
    let raw = (tokens * 10f64.powi(decimals as i32)).ceil();
    if !raw.is_finite() || raw < 1.0 {
        1
    } else {
        raw as u128
    }
}

async fn send_telegram_stdin(script_path: &str, msg: &str) {
    let script = script_path.to_string();
    let payload = msg.to_string();
    let _ = tokio::task::spawn_blocking(move || {
        let mut cmd = Command::new("python3");
        cmd.arg(&script)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(mut child) = cmd.spawn() {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(payload.as_bytes());
            }
            let _ = child.wait();
        }
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crossing_bypasses_only_a_healthy_probe() {
        let mut state = Attempts::default();
        let t = Instant::now();
        let cooldown = Duration::from_secs(15);
        assert!(state.begin(t, 1.00045));
        let shock = t + Duration::from_secs(3);
        assert!(!state.eligible(shock, 1.0, cooldown));
        assert!(state.eligible(shock, 0.99999, cooldown));
        state.pending_hash = Some("tx".into());
        assert!(!state.begin(shock, 0.99999));
        assert!(!state.begin(t + cooldown, 0.99999));
        state.pending_hash = None;
        assert!(state.begin(shock, 0.99999));
        assert!(!state.eligible(shock, 0.999, cooldown));
        assert!(!state.eligible(shock, 1.0001, cooldown));
        assert!(state.eligible(shock + cooldown, 0.999, cooldown));
    }

    #[test]
    fn test_dynamic_gas_bid_scaling_and_guardrails() {
        let cfg = ExecutionConfig {
            min_net_profit_usd: 2.0,
            max_gas_cost_share_pct: 35.0,
            max_priority_fee_gwei: 50.0,
            min_priority_fee_gwei: 0.15,
            ..Default::default()
        };

        // Case 1: Small $10 profit at HYPE=$70, gasLimit=750k, basefee=0.1 gwei
        // 35% budget = $3.50 -> ~0.05 HYPE / 750k gas = 66.6 gwei -> capped at 50 gwei!
        // At 50.1 gwei * 750k gas = 0.037575 HYPE = $2.63 -> net = $7.37 >= $2.0 -> PASS!
        let bid_small = compute_dynamic_gas_bid(10.0, 100_000_000, 750_000, 70.0, &cfg).unwrap();
        assert_eq!(bid_small.priority_fee_wei, 50_000_000_000);
        assert!(bid_small.net_after_gas_usd > 7.0);

        // Case 2: $4.00 profit -> 35% budget = $1.40 -> ~0.02 HYPE / 750k gas = 26.6 gwei (< 50 gwei cap)
        let bid_mid = compute_dynamic_gas_bid(4.00, 100_000_000, 750_000, 70.0, &cfg).unwrap();
        assert!(bid_mid.priority_fee_wei > 20_000_000_000 && bid_mid.priority_fee_wei < 30_000_000_000);
        assert!(bid_mid.net_after_gas_usd >= 2.55);
    }

    #[test]
    fn test_dynamic_gas_bid_rejects_unprofitable() {
        let cfg = ExecutionConfig {
            min_net_profit_usd: 2.0,
            max_gas_cost_share_pct: 35.0,
            max_priority_fee_gwei: 50.0,
            min_priority_fee_gwei: 0.15,
            ..Default::default()
        };
        // $1.50 profit < $2.00 min_net_profit_usd -> rejected
        assert!(compute_dynamic_gas_bid(1.50, 100_000_000, 750_000, 70.0, &cfg).is_none());
        // $4.00 profit -> 35% budget = $1.40 -> net = $2.60 >= $2.00 -> approved
        let bid = compute_dynamic_gas_bid(4.00, 100_000_000, 750_000, 70.0, &cfg).unwrap();
        assert!(bid.net_after_gas_usd >= 2.55);
        assert!(bid.est_gas_usd <= 1.45);
    }

    fn mock_usde_usdc_pool(usdc_depth_usd: f64) -> (Vec<ResolvedPool>, HashMap<usize, PoolState>, [u8; 20], [u8; 20]) {
        use mev_core::config::TokenConfig;
        let usde_addr = "0x5d3a1ff2b6bab83b63cd9ad0787074081a52ef34";
        let usdc_addr = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
        let pool_hex = "0xedaf6ca46fb852d4ab0a2e9449d267cf03213f05";
        let pool_addr = parse_address(pool_hex).unwrap();
        let t0 = TokenConfig {
            symbol: "USDe".into(),
            address: usde_addr.into(),
            decimals: 18,
            is_stable: true,
            hc_symbol: None,
        };
        let t1 = TokenConfig {
            symbol: "USDC".into(),
            address: usdc_addr.into(),
            decimals: 6,
            is_stable: true,
            hc_symbol: None,
        };
        let pool = ResolvedPool {
            id: 0,
            name: "AERO-USDe-USDC-1bp".into(),
            dex: "Aerodrome".into(),
            kind: "v3".into(),
            address: pool_addr,
            address_hex: pool_hex.into(),
            token0: t0,
            token1: t1,
            fee_bps: 1.0,
        };
        // V3 constant-price parity: price_1_per_0 = 1.0 * 10^(6-18) = 1e-12 -> sqrt_p = 1e-6.
        // PoolState::from_raw computes virtual_res1 = (L * s) / 10^dec1.
        // With s = 1e-6 and dec1 = 6: virtual_res1 = usdc_depth_usd => L = usdc_depth_usd * 1e12.
        let sqrt_price_x96 = 1e-6_f64 * mev_core::math::Q96;
        let liquidity = (usdc_depth_usd * 1e12) as u128;
        let st = PoolState::from_raw(&pool, 75_122_763, sqrt_price_x96, -276324, liquidity, None)
            .expect("valid mock USDe/USDC pool state");
        let mut states = HashMap::new();
        states.insert(0, st);
        (
            vec![pool],
            states,
            parse_address(usde_addr).unwrap(),
            parse_address(usdc_addr).unwrap(),
        )
    }

    #[test]
    fn test_morpho_whale_69m_and_26m_and_regular_500_regression() {
        // Reproduces the exact Base USDe/USDC pool (~$673,850 depth) and the two audited whales
        // ($69,551,696 and $26,668,397) + a regular $500 position!
        let (pools, states, usde, usdc) = mock_usde_usdc_pool(673_850.0);

        // 1. $69.55M whale: 100% tier MUST be rejected by pool depth, while $2.5k/$10k/$50k/$150k
        //    tiers MUST strictly obey their USD caps (NO 5%=$3.48M floor!) AND produce valid routes!
        let shares_69m: u128 = 69_551_696_000_000_000_000;
        let coll_69m: u128 = 76_000_000_000_000_000_000_000_000;
        let plan69 = plan_morpho_tiered_routes(
            usde, usdc, shares_69m, coll_69m, 76_000_000.0, 69_551_696.0, &pools, &states,
        );
        assert!(
            plan69.rejected_reasons.iter().any(|r| r.starts_with("100%_shares")),
            "100% whale tier must be recorded as rejected, got {:?}",
            plan69.rejected_reasons
        );
        assert!(
            !plan69.routable.is_empty(),
            "smaller USD-capped tiers must STILL be routable on $673k pool!"
        );
        for t in &plan69.routable {
            assert!(
                t.target_usd <= 150_000.0 + 1e-6,
                "whale tier {} must stay <= $150k, got ${}",
                t.label,
                t.target_usd
            );
            let actual_frac = (t.repaid_shares as f64) / (shares_69m as f64);
            let actual_usd = actual_frac * 69_551_696.0;
            assert!(
                (actual_usd - t.target_usd).abs() < 10.0,
                "shares must match exact USD cap (no 5% floor!): target={} actual={}",
                t.target_usd,
                actual_usd
            );
        }

        // 2. $26.67M whale: same strict USD caps + routable small tiers
        let shares_26m: u128 = 26_668_397_000_000_000_000;
        let plan26 = plan_morpho_tiered_routes(
            usde, usdc, shares_26m, 29_000_000_000_000_000_000_000_000, 29_000_000.0, 26_668_397.0,
            &pools, &states,
        );
        assert!(!plan26.routable.is_empty());
        assert!(plan26.routable.iter().all(|t| t.target_usd <= 150_000.0));

        // 3. Regular $500 position: full 100%_shares + 100%_coll BOTH routable with zero rejections
        let plan500 = plan_morpho_tiered_routes(
            usde, usdc, 500_000_000_000_000, 550_000_000_000_000_000_000, 550.0, 500.0,
            &pools, &states,
        );
        assert!(plan500.rejected_reasons.is_empty());
        assert!(plan500.routable.iter().any(|t| t.label == "100%_shares"));
        assert!(plan500.routable.iter().any(|t| t.label == "100%_coll"));
    }

    #[test]
    fn test_aave_whale_2m_tiered_routing_never_drops_pair() {
        let (pools, states, usde, usdc) = mock_usde_usdc_pool(673_850.0);
        // $2.06M Aave V3 whale (50% close factor -> $1.03M max cover > 15% impact on $673k pool!)
        let d_raw: u128 = 2_066_488_000_000; // 6 dec USDC
        let plan = plan_aave_tiered_routes(
            usde,
            usdc,
            2_500_000.0,
            2_500_000.0,
            d_raw,
            2_066_488.0,
            0.5,
            500.0,
            1_000_000_000_000,
            &pools,
            &states,
        );
        assert!(
            plan.rejected_reasons.iter().any(|r| r.starts_with("full(")),
            "full $1.03M tier should exceed 15% impact, got {:?}",
            plan.rejected_reasons
        );
        assert!(
            !plan.routable.is_empty(),
            "smaller $2.5k-$150k Aave whale tiers MUST remain routable!"
        );
        assert!(plan.routable.iter().all(|t| t.target_usd <= 150_000.0));
    }

    #[test]
    fn test_morpho_skips_100pct_coll_when_not_bad_debt_and_aave_adds_dust_headroom() {
        let (pools, states, usde, usdc) = mock_usde_usdc_pool(673_850.0);

        // Normal liquidation (HF=0.995): 100%_coll would mathematically panic 0x11 -> must be omitted
        let p_norm = plan_morpho_tiered_routes_with_hf(
            usde, usdc, 500_000_000_000_000, 550_000_000_000_000_000_000, 550.0, 500.0,
            0.995, &pools, &states,
        );
        assert!(p_norm.routable.iter().any(|t| t.label == "100%_shares"));
        assert!(!p_norm.routable.iter().any(|t| t.label == "100%_coll"));

        // Bad-debt liquidation (HF=0.94): 100%_coll MUST be included
        let p_bad = plan_morpho_tiered_routes_with_hf(
            usde, usdc, 500_000_000_000_000, 550_000_000_000_000_000_000, 550.0, 500.0,
            0.94, &pools, &states,
        );
        assert!(p_bad.routable.iter().any(|t| t.label == "100%_coll"));

        // Aave V3.3 small-position MustNotLeaveDust protection:
        // $1,560 coll / $1,801 debt with abundant 0bp Morpho liquidity -> full tier borrows 101% of d_raw
        let d_raw: u128 = 1_801_000_000;
        let aave_plan = plan_aave_tiered_routes(
            usde,
            usdc,
            1_560.0,
            1_560.0,
            d_raw,
            1_801.0,
            1.0,
            500.0,
            10_000_000_000,
            &pools,
            &states,
        );
        let full = aave_plan.routable.iter().find(|t| t.label == "full_morpho_0bp_fl").unwrap();
        assert!(full.use_morpho_fl);
        assert_eq!(full.debt_to_cover, d_raw + d_raw / 100);
    }

    #[test]
    fn test_parse_realized_profit_from_receipt_and_eligibility() {
        let liq = "0x77f3181f782188e6ccd7e1400c97cf3696ae822a";
        // 5 ABI words: coll, debt, seized, repaid, profit (12_345_678 = 0xbc614e)
        let data = format!(
            "0x{}{}{}{}{:064x}",
            "0".repeat(64),
            "0".repeat(64),
            "0".repeat(64),
            "0".repeat(64),
            12_345_678u128
        );
        let rcpt = json!({
            "logs": [
                {
                    "address": "0x0000000000000000000000000000000000000001",
                    "topics": [TOPIC_LIQ_EXECUTED],
                    "data": data,
                },
                {
                    "address": "0x77F3181F782188e6Ccd7E1400c97CF3696Ae822A",
                    "topics": [TOPIC_LIQ_EXECUTED, "0x01", "0x02"],
                    "data": data,
                }
            ]
        });
        assert_eq!(parse_realized_profit_from_receipt(&rcpt, liq), Some(12_345_678));
        assert_eq!(
            parse_realized_profit_from_receipt(&rcpt, "0x0000000000000000000000000000000000000002"),
            None
        );

        // Eligibility check skips throttled items without deadlocking expired pending entries
        let mut cfg = mev_core::config::ShadowConfig::load(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config/base.toml"),
        )
        .unwrap();
        cfg.execution.borrower_cooldown_secs = 15;
        let mut exec = LiquidationExecutor::new(&cfg, false, None).unwrap();
        let item_healthy = ActionableLiquidation::Aave {
            protocol_name: "AaveV3Base".into(),
            pool_addr: [0x11u8; 20],
            borrower: [0x22u8; 20],
            borrower_hex: "0x2222222222222222222222222222222222222222".into(),
            collateral_usd: 1000.0,
            debt_usd: 950.0,
            health_factor: 1.0002,
            close_factor: 0.5,
            est_net_profit_usd: 25.0,
        };
        let item_liq = ActionableLiquidation::Aave {
            protocol_name: "AaveV3Base".into(),
            pool_addr: [0x11u8; 20],
            borrower: [0x22u8; 20],
            borrower_hex: "0x2222222222222222222222222222222222222222".into(),
            collateral_usd: 1000.0,
            debt_usd: 950.0,
            health_factor: 0.998,
            close_factor: 0.5,
            est_net_profit_usd: 25.0,
        };
        assert!(exec.has_eligible_actionable(std::slice::from_ref(&item_healthy)));
        let (key, _) = item_healthy.identity();
        exec.attempts.entry(key).or_default().begin(Instant::now(), 1.0002);
        // Same healthy probe within cooldown -> throttled
        assert!(!exec.has_eligible_actionable(std::slice::from_ref(&item_healthy)));
        // Crossing into HF < 1.0 -> immediately eligible
        assert!(exec.has_eligible_actionable(std::slice::from_ref(&item_liq)));
        // Liquidatable attempt within cooldown -> throttled
        exec.attempts.entry(key).or_default().begin(Instant::now(), 0.998);
        assert!(!exec.has_eligible_actionable(std::slice::from_ref(&item_liq)));
    }

    #[test]
    fn test_resolve_native_gas_usd_price_supports_sub_dollar_pol_and_avax() {
        let mut px = HashMap::new();
        px.insert("WPOL".into(), 0.24);
        px.insert("WAVAX".into(), 22.5);
        px.insert("WETH".into(), 3100.0);
        px.insert("WHYPE".into(), 68.0);

        // Must NOT clamp POL up to $1.0 or fall back to HYPE=$50!
        assert!((resolve_native_gas_usd_price("POL", &px) - 0.24).abs() < 1e-9);
        assert!((resolve_native_gas_usd_price("WPOL", &px) - 0.24).abs() < 1e-9);
        assert!((resolve_native_gas_usd_price("MATIC", &px) - 0.24).abs() < 1e-9);
        assert!((resolve_native_gas_usd_price("AVAX", &px) - 22.5).abs() < 1e-9);
        assert!((resolve_native_gas_usd_price("ETH", &px) - 3100.0).abs() < 1e-9);
        assert!((resolve_native_gas_usd_price("HYPE", &px) - 68.0).abs() < 1e-9);

        // Fallback sanity when price map is empty
        let empty = HashMap::new();
        assert!((resolve_native_gas_usd_price("POL", &empty) - 0.35).abs() < 1e-9);
        assert!((resolve_native_gas_usd_price("AVAX", &empty) - 25.0).abs() < 1e-9);
    }
}
