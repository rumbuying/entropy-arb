use anyhow::{anyhow, Context, Result};
use futures_util::future::join_all;
use mev_core::abi::{
    decode_aave_reserve_data, decode_address_array, decode_erc20_symbol, encode_aave_get_reserve_data,
    encode_balance_of, encode_liquidate_aave, encode_liquidate_morpho, format_address, parse_address,
    read_address_word, read_u128_word, Call3, SEL_AAVE_GET_RESERVES_LIST, SEL_ERC20_SYMBOL, SEL_OWNER,
};
use mev_core::config::{ExecutionConfig, LendingProtocolConfig, ResolvedPool, ShadowConfig};
use mev_core::math::PoolState;
use mev_core::route::find_best_swap_routes;
use mev_core::tx::{Eip1559Tx, EvmSigner};
use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

use crate::lending_sync::ActionableLiquidation;
use crate::rpc::EvmRpcClient;

#[derive(Debug, Clone)]
struct AaveReserveMeta {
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
    borrower_last_attempt: HashMap<String, Instant>,
    recent_txs: VecDeque<Instant>,
}

impl LiquidationExecutor {
    pub fn new(
        shadow_cfg: &ShadowConfig,
        live_mode: bool,
        private_key_opt: Option<&str>,
    ) -> Result<Self> {
        let cfg = shadow_cfg.execution.clone();
        let morpho_addr = shadow_cfg
            .lending
            .protocols
            .iter()
            .find(|p| p.kind == "morpho_blue")
            .and_then(|p| parse_address(&p.pool_address).ok());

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
            borrower_last_attempt: HashMap::new(),
            recent_txs: VecDeque::new(),
        })
    }

    pub fn is_live_armed(&self) -> bool {
        self.live_mode && self.cfg.enabled && !self.cfg.dry_run && self.signer.is_some()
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

    pub async fn handle_actionable(
        &mut self,
        rpc: &EvmRpcClient,
        block_number: u64,
        basefee_wei: u64,
        pools: &[ResolvedPool],
        pool_states: &HashMap<usize, PoolState>,
        usd_prices: &HashMap<String, f64>,
        items: &[ActionableLiquidation],
    ) {
        if items.is_empty() {
            return;
        }
        for item in items {
            let cooldown_key = match item {
                ActionableLiquidation::Morpho {
                    protocol_label,
                    borrower_hex,
                    ..
                } => format!("{}:{}", protocol_label, borrower_hex),
                ActionableLiquidation::Aave {
                    protocol_name,
                    borrower_hex,
                    ..
                } => format!("{}:{}", protocol_name, borrower_hex),
            };
            if let Some(last) = self.borrower_last_attempt.get(&cooldown_key) {
                if last.elapsed() < Duration::from_secs(self.cfg.borrower_cooldown_secs) {
                    continue;
                }
            }
            self.borrower_last_attempt
                .insert(cooldown_key.clone(), Instant::now());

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
                        )
                        .await
                    {
                        warn!(key = %cooldown_key, "Morpho liquidation simulation/exec error: {:#}", e);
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
                        )
                        .await
                    {
                        warn!(key = %cooldown_key, "Aave liquidation simulation/exec error: {:#}", e);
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
    ) -> Result<()> {
        let ActionableLiquidation::Morpho {
            protocol_label,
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

        let routes = find_best_swap_routes(
            market_params.collateral_token,
            market_params.loan_token,
            *collateral_human,
            pools,
            pool_states,
            3,
            2,
        );
        if routes.is_empty() {
            warn!(
                protocol = %protocol_label,
                borrower = %borrower_hex,
                hf = format!("{:.4}", health_factor),
                debt_usd = format!("{:.2}", debt_usd),
                "[LIQ_NO_ROUTE] no live V3/Algebra DEX swap route configured for collateral->loan pair"
            );
            return Ok(());
        }

        let Some(liq_addr) = self.liquidator_contract else {
            info!(
                block = block_number,
                protocol = %protocol_label,
                borrower = %borrower_hex,
                hf = format!("{:.4}", health_factor),
                debt_usd = format!("{:.2}", debt_usd),
                est_profit_usd = format!("{:.2}", est_net_profit_usd),
                best_route = %routes[0].route_desc,
                "[LIQ_ROUTE_READY] liquidator contract not deployed yet (dry shadow telemetry)"
            );
            return Ok(());
        };

        // Build exact-profit minimum threshold in loanToken raw units
        let min_profit_raw = usd_to_raw_u128(self.cfg.min_net_profit_usd, *loan_px_usd, *loan_decimals);

        // Candidate sizing pairs (seized_assets, repaid_shares, label):
        // 1) Full debt share repayment (standard healthy-collateral liquidation)
        // 2) Full collateral seizure (protects against bad-debt arithmetic underflow if HF < 1/LIF!)
        // 3) If large whale (> $15k), also try a capped ~$15k chunk to avoid excessive pool slippage
        let mut sizes: Vec<(u128, u128, &'static str)> = vec![
            (0, *borrow_shares_raw, "100%_shares"),
            (*collateral_raw, 0, "100%_coll"),
        ];
        if *debt_usd > 15_000.0 && *borrow_shares_raw > 10 {
            let frac = (15_000.0 / *debt_usd).min(0.5).max(0.05);
            let partial_shares = ((*borrow_shares_raw as f64) * frac) as u128;
            if partial_shares > 0 {
                sizes.push((0, partial_shares, "capped_15k_shares"));
            }
        }

        let mut candidates: Vec<(Vec<u8>, String)> = Vec::new();
        for (idx, route) in routes.iter().enumerate() {
            for &(seized, shares, sz_lbl) in &sizes {
                // Only test partial/fallback sizes on the #1 route to keep eth_call count <= 4
                if idx > 0 && sz_lbl != "100%_shares" {
                    continue;
                }
                let cd = encode_liquidate_morpho(
                    market_params,
                    borrower,
                    seized,
                    shares,
                    &route.steps,
                    min_profit_raw,
                );
                candidates.push((cd, format!("{} [{}]", route.route_desc, sz_lbl)));
            }
        }

        self.simulate_and_maybe_execute(
            rpc,
            block_number,
            basefee_wei,
            usd_prices,
            liq_addr,
            protocol_label,
            borrower_hex,
            *health_factor,
            *debt_usd,
            loan_symbol,
            *loan_decimals,
            *loan_px_usd,
            self.cfg.gas_limit_morpho,
            &candidates,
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

        // Single Multicall3: borrower aToken + variableDebtToken balances + optional Morpho flashloan liquidity
        let has_morpho = self.morpho_addr.is_some();
        let stride = if has_morpho { 3 } else { 2 };
        let mut calls = Vec::with_capacity(reserves.len() * stride);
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

        let mut coll_list: Vec<(&AaveReserveMeta, u128, f64, f64)> = Vec::new();
        let mut debt_list: Vec<(&AaveReserveMeta, u128, f64, f64, u128)> = Vec::new();

        for (i, r) in reserves.iter().enumerate() {
            let a_res = &results[i * stride];
            let d_res = &results[i * stride + 1];
            let m_bal = if has_morpho {
                let m_res = &results[i * stride + 2];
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
                if raw > 0 {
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

        // Pick best (collateral, debt) pair that has a live V3/Algebra swap route
        let mut chosen: Option<(
            &AaveReserveMeta,
            f64,
            f64,
            &AaveReserveMeta,
            u128,
            f64,
            u128,
            Vec<mev_core::route::SwapRouteCandidate>,
        )> = None;
        for &(c_meta, _c_raw, c_human, c_usd) in &coll_list {
            for &(d_meta, d_raw, _d_human, d_usd, morpho_bal) in &debt_list {
                let routes = find_best_swap_routes(
                    c_meta.asset,
                    d_meta.asset,
                    c_human,
                    pools,
                    pool_states,
                    3,
                    2,
                );
                if !routes.is_empty() {
                    chosen = Some((
                        c_meta, c_human, c_usd, d_meta, d_raw, d_usd, morpho_bal, routes,
                    ));
                    break;
                }
            }
            if chosen.is_some() {
                break;
            }
        }

        let Some((c_meta, _c_human, c_usd, d_meta, d_raw, d_usd, morpho_bal, routes)) = chosen else {
            warn!(
                protocol = %protocol_name,
                borrower = %borrower_hex,
                hf = format!("{:.4}", health_factor),
                coll_count = coll_list.len(),
                debt_count = debt_list.len(),
                "[LIQ_NO_ROUTE] no routable Aave V3 (collateral, debt) pair found"
            );
            return Ok(());
        };

        let d_px = self.resolve_token_usd_price(&d_meta.symbol, d_meta.is_stable, usd_prices);
        // Cap debtToCover by close_factor AND by collateral value (divided by 1 + bonus)
        let bonus_mult = 1.0 + (c_meta.liq_bonus_bps.max(500.0) / 10_000.0);
        let max_by_coll_usd = c_usd / bonus_mult;
        let target_debt_usd = (d_usd * *close_factor).min(max_by_coll_usd);
        let target_ratio = (target_debt_usd / d_usd).min(*close_factor).max(0.01);
        let primary_debt_raw = (((d_raw as f64) * target_ratio) as u128).max(1);
        let use_morpho_fl = morpho_bal >= primary_debt_raw;

        let proto_pair = format!("{}({}/{})", protocol_name, c_meta.symbol, d_meta.symbol);
        let Some(liq_addr) = self.liquidator_contract else {
            info!(
                block = block_number,
                protocol = %proto_pair,
                borrower = %borrower_hex,
                hf = format!("{:.4}", health_factor),
                debt_usd = format!("{:.2}", debt_usd),
                target_cover_usd = format!("{:.2}", target_debt_usd),
                use_morpho_0bp_fl = use_morpho_fl,
                est_profit_usd = format!("{:.2}", est_net_profit_usd),
                best_route = %routes[0].route_desc,
                "[LIQ_ROUTE_READY] liquidator contract not deployed yet (dry shadow telemetry)"
            );
            return Ok(());
        };

        let min_profit_raw = usd_to_raw_u128(self.cfg.min_net_profit_usd, d_px, d_meta.decimals);

        let mut sizes: Vec<(u128, bool, &'static str)> = vec![(
            primary_debt_raw,
            use_morpho_fl,
            if use_morpho_fl {
                "full_morpho_0bp_fl"
            } else {
                "full_aave_fl"
            },
        )];
        if primary_debt_raw > 10 {
            let half = primary_debt_raw / 2;
            let half_morpho = morpho_bal >= half;
            sizes.push((half, half_morpho, "half_size"));
        }

        let mut candidates: Vec<(Vec<u8>, String)> = Vec::new();
        for (idx, route) in routes.iter().enumerate() {
            for &(cover, fl_morpho, lbl) in &sizes {
                if idx > 0 && lbl != "full_morpho_0bp_fl" && lbl != "full_aave_fl" {
                    continue;
                }
                let cd = encode_liquidate_aave(
                    &c_meta.asset,
                    &d_meta.asset,
                    borrower,
                    cover,
                    fl_morpho,
                    &route.steps,
                    min_profit_raw,
                );
                candidates.push((cd, format!("{} [{}]", route.route_desc, lbl)));
            }
        }

        self.simulate_and_maybe_execute(
            rpc,
            block_number,
            basefee_wei,
            usd_prices,
            liq_addr,
            &proto_pair,
            borrower_hex,
            *health_factor,
            *debt_usd,
            &d_meta.symbol,
            d_meta.decimals,
            d_px,
            self.cfg.gas_limit_aave,
            &candidates,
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
        borrower_hex: &str,
        health_factor: f64,
        debt_usd: f64,
        profit_symbol: &str,
        profit_decimals: u8,
        profit_px_usd: f64,
        gas_limit: u64,
        candidates: &[(Vec<u8>, String)],
    ) -> Result<()> {
        let liq_hex = format_address(&liq_addr);
        let from_hex = self.owner_addr.map(|a| format_address(&a));

        // Dispatch all pre-flight eth_call simulations AND (when live-armed) pending nonce lookup
        // in parallel (~20ms single RTT instead of ~120ms sequential!).
        let sim_futs: Vec<_> = candidates
            .iter()
            .map(|(cd, desc)| {
                let from_ref = from_hex.as_deref();
                let liq_ref = liq_hex.as_str();
                async move { (rpc.eth_call_from(from_ref, liq_ref, cd).await, cd, desc) }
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

        let mut best: Option<(u128, Vec<u8>, String, f64)> = None;
        let mut last_err = String::new();

        for (res, cd, desc) in sim_results {
            match res {
                Ok((ret, sim_ms)) => {
                    if ret.len() >= 32 {
                        let profit_raw = read_u128_word(&ret, 0).unwrap_or(0);
                        if profit_raw > 0
                            && best
                                .as_ref()
                                .map(|(bp, _, _, _)| profit_raw > *bp)
                                .unwrap_or(true)
                        {
                            best = Some((profit_raw, cd.clone(), desc.clone(), sim_ms));
                        }
                    }
                }
                Err(e) => {
                    last_err = format!("{:#}", e);
                }
            }
        }

        let Some((profit_raw, best_cd, best_desc, sim_ms)) = best else {
            info!(
                block = block_number,
                protocol = %protocol_label,
                borrower = %borrower_hex,
                hf = format!("{:.4}", health_factor),
                candidates = candidates.len(),
                reason = %last_err,
                "[LIQ_SIM_REVERT] pre-flight eth_call rejected (0 gas spent)"
            );
            return Ok(());
        };

        let scale = 10f64.powi(profit_decimals as i32);
        let profit_human = (profit_raw as f64) / scale;
        let profit_usd = profit_human * profit_px_usd;
        let native_fallback_px = if self.native_token_symbol.to_uppercase().contains("ETH") {
            3400.0
        } else {
            50.0
        };
        let native_usd = usd_prices
            .get(&self.native_token_symbol)
            .copied()
            .or_else(|| {
                if self.native_token_symbol.to_uppercase().contains("ETH") {
                    usd_prices.get("WETH").copied().or_else(|| usd_prices.get("ETH").copied())
                } else {
                    usd_prices.get("WHYPE").copied().or_else(|| usd_prices.get("HYPE").copied())
                }
            })
            .filter(|p| *p > 0.0 && p.is_finite())
            .unwrap_or(native_fallback_px)
            .max(1.0);

        let Some(gas_bid) =
            compute_dynamic_gas_bid(profit_usd, basefee_wei, gas_limit, native_usd, &self.cfg)
        else {
            info!(
                block = block_number,
                protocol = %protocol_label,
                borrower = %borrower_hex,
                profit_usd = format!("{:.2}", profit_usd),
                route = %best_desc,
                "[LIQ_SIM_SKIP_GAS] simulated profit below net-of-gas threshold"
            );
            return Ok(());
        };

        if !self.is_live_armed() {
            info!(
                block = block_number,
                protocol = %protocol_label,
                borrower = %borrower_hex,
                hf = format!("{:.4}", health_factor),
                debt_usd = format!("{:.2}", debt_usd),
                sim_profit = format!("{:.4} {} (${:.2})", profit_human, profit_symbol, profit_usd),
                net_after_gas_usd = format!("{:.2}", gas_bid.net_after_gas_usd),
                tip_gwei = format!("{:.3}", gas_bid.priority_fee_wei as f64 / 1e9),
                est_gas_usd = format!("{:.4}", gas_bid.est_gas_usd),
                sim_ms = format!("{:.1}", sim_ms),
                route = %best_desc,
                "[LIQ_SIM_OK] DRY-RUN passed atomic eth_call (0 gas spent)"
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
        let tx_hash = rpc.eth_send_raw_transaction(&signed.raw_tx).await?;
        self.recent_txs.push_back(Instant::now());

        info!(
            chain = %self.chain_name,
            block = block_number,
            tx_hash = %tx_hash,
            nonce = nonce,
            protocol = %protocol_label,
            borrower = %borrower_hex,
            sim_profit = format!("{:.4} {} (${:.2})", profit_human, profit_symbol, profit_usd),
            tip_gwei = format!("{:.3}", gas_bid.priority_fee_wei as f64 / 1e9),
            max_fee_gwei = format!("{:.3}", gas_bid.max_fee_wei as f64 / 1e9),
            route = %best_desc,
            "[LIQ_TX_SENT] atomic liquidation tx broadcast"
        );

        // Spawn non-blocking receipt watcher + optional Telegram alert
        let rpc_clone = rpc.clone();
        let tg_script = self.cfg.telegram_notify_script.clone();
        let chain_owned = self.chain_name.clone();
        let native_sym = self.native_token_symbol.clone();
        let label_owned = protocol_label.to_string();
        let borrower_owned = borrower_hex.to_string();
        let profit_desc = format!("{:.4} {} (${:.2})", profit_human, profit_symbol, profit_usd);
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
                        let cost_native = ((gas_used as f64) * (eff_px as f64)) / 1e18;
                        if ok {
                            info!(
                                chain = %chain_owned,
                                tx_hash = %tx_hash,
                                protocol = %label_owned,
                                borrower = %borrower_owned,
                                sim_profit = %profit_desc,
                                gas_used = gas_used,
                                cost_native = format!("{:.6} {}", cost_native, native_sym),
                                "[LIQ_TX_CONFIRMED] SUCCESS!"
                            );
                        } else {
                            warn!(
                                chain = %chain_owned,
                                tx_hash = %tx_hash,
                                protocol = %label_owned,
                                borrower = %borrower_owned,
                                gas_used = gas_used,
                                cost_native = format!("{:.6} {}", cost_native, native_sym),
                                "[LIQ_TX_CONFIRMED] REVERTED on-chain (likely raced)"
                            );
                        }
                        if !tg_script.trim().is_empty() {
                            let icon = if ok { "✅ 清算成交" } else { "⚠️ 清算竞拍回滚" };
                            let msg = format!(
                                "⚡ {} Liquidator {}\n协议: {}\n账户: {}\n模拟毛利: {}\nGas: {} ({:.6} {})\nTx: {}",
                                chain_owned, icon, label_owned, borrower_owned, profit_desc, gas_used, cost_native, native_sym, tx_hash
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
        0.0
    }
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
}
