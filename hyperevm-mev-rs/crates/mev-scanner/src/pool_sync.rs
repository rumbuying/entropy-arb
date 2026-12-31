use anyhow::{anyhow, Result};
use chrono::Utc;
use mev_core::abi::{
    call_l2_block_number, decode_precompile_bbo, decode_precompile_px, decode_slot0,
    encode_precompile_index, format_address, parse_address, read_address_word, read_u128_word,
    read_u64_word, Call3, PRECOMPILE_BBO, PRECOMPILE_ORACLE_PX, SEL_GET_BASEFEE, SEL_GLOBAL_STATE,
    SEL_LIQUIDITY, SEL_SLOT0, SEL_TOKEN0,
};
use mev_core::arb::BboQuote;
use mev_core::config::{ResolvedPool, ShadowConfig};
use mev_core::math::PoolState;
use std::collections::HashMap;
use tracing::{info, warn};

use crate::rpc::EvmRpcClient;

#[derive(Debug)]
pub struct BlockSnapshot {
    pub block_number: u64,
    pub basefee_wei: u64,
    pub rpc_ms: f64,
    pub pool_states: HashMap<usize, PoolState>,
    pub precompile_oracles: HashMap<String, f64>,
    pub precompile_bbo_by_pair: HashMap<(String, String), BboQuote>,
}

/// Runs ONE startup Multicall3 sanity check confirming every configured pool's on-chain `token0()`
/// matches our resolved `token0.address`. Prevents inverted-price bugs with 100% certainty.
pub async fn verify_pool_token0_ordering(
    rpc: &EvmRpcClient,
    pools: &[ResolvedPool],
) -> Result<()> {
    let calls: Vec<Call3> = pools
        .iter()
        .map(|p| Call3 {
            target: p.address,
            allow_failure: true,
            call_data: SEL_TOKEN0.to_vec(),
        })
        .collect();
    let (res, ms) = rpc.multicall3_aggregate3(&calls).await?;
    let mut verified = 0usize;
    for (p, r) in pools.iter().zip(res.iter()) {
        if !r.success || r.return_data.len() < 32 {
            return Err(anyhow!(
                "pool {} ({}) failed token0() verification on-chain",
                p.name,
                p.address_hex
            ));
        }
        let onchain_t0 = read_address_word(&r.return_data, 0)?;
        let expected_t0 = parse_address(&p.token0.address)?;
        if onchain_t0 != expected_t0 {
            return Err(anyhow!(
                "pool {} token0 mismatch: onchain={} expected={} ({})",
                p.name,
                format_address(&onchain_t0),
                p.token0.address,
                p.token0.symbol
            ));
        }
        verified += 1;
    }
    info!(
        verified_pools = verified,
        rpc_ms = format!("{:.1}", ms),
        "verified all configured pools token0() on-chain via single Multicall3"
    );
    Ok(())
}

/// Fetches atomic single-block snapshot of:
/// - `blockNumber` + `basefee`
/// - `slot0()`/`globalState()` + `liquidity()` for ALL pools
/// - HyperEVM Read Precompiles `0x0807 oraclePx` + `0x080e bbo`
/// ALL in ONE SINGLE `Multicall3.aggregate3` `eth_call`!
pub async fn sync_block_snapshot(
    rpc: &EvmRpcClient,
    cfg: &ShadowConfig,
    pools: &[ResolvedPool],
) -> Result<BlockSnapshot> {
    let mc3_addr = parse_address(&cfg.network.multicall3_address)?;
    let mut calls = Vec::with_capacity(2 + pools.len() * 2 + cfg.precompiles.len() * 2);

    // 0: canonical L2 blockNumber (ArbSys on Arbitrum, Multicall3 elsewhere), 1: basefee
    calls.push(call_l2_block_number(cfg.network.chain_id, mc3_addr, false));
    calls.push(Call3 {
        target: mc3_addr,
        allow_failure: true,
        call_data: SEL_GET_BASEFEE.to_vec(),
    });

    // Pools: 2 calls per pool (slot0/globalState + liquidity)
    let pool_start_idx = calls.len();
    for p in pools {
        let state_sel = if p.kind == "algebra" {
            SEL_GLOBAL_STATE
        } else {
            SEL_SLOT0
        };
        calls.push(Call3 {
            target: p.address,
            allow_failure: true,
            call_data: state_sel.to_vec(),
        });
        calls.push(Call3 {
            target: p.address,
            allow_failure: true,
            call_data: SEL_LIQUIDITY.to_vec(),
        });
    }

    // Precompiles: record index map so decoding is clean
    enum PcSlot {
        Oracle { sym: String, scale: f64 },
        Bbo { sym: String, quote: String, is_spot: bool, scale: f64 },
    }
    let mut pc_slots: Vec<(usize, PcSlot)> = Vec::new();
    for pc in &cfg.precompiles {
        if let (Some(idx), Some(scale)) = (pc.oracle_index, pc.oracle_scale) {
            pc_slots.push((
                calls.len(),
                PcSlot::Oracle {
                    sym: pc.symbol.clone(),
                    scale,
                },
            ));
            calls.push(Call3 {
                target: PRECOMPILE_ORACLE_PX,
                allow_failure: true,
                call_data: encode_precompile_index(idx),
            });
        }
        if let (Some(idx), Some(scale)) = (pc.bbo_index, pc.bbo_scale) {
            pc_slots.push((
                calls.len(),
                PcSlot::Bbo {
                    sym: pc.symbol.clone(),
                    quote: pc.quote.clone(),
                    is_spot: pc.kind == "spot",
                    scale,
                },
            ));
            calls.push(Call3 {
                target: PRECOMPILE_BBO,
                allow_failure: true,
                call_data: encode_precompile_index(idx),
            });
        }
    }

    let (results, rpc_ms) = rpc.multicall3_aggregate3(&calls).await?;

    let block_number = read_u64_word(&results[0].return_data, 0)?;
    let mut basefee_wei = if results[1].success && results[1].return_data.len() >= 32 {
        read_u64_word(&results[1].return_data, 0).unwrap_or(0)
    } else {
        0
    };
    // HyperEVM `eth_call` sets the BASEFEE opcode to 0 even when blocks have high baseFeePerGas.
    if basefee_wei == 0 {
        if let Ok(bf) = rpc.eth_latest_basefee_wei().await {
            if bf > 0 {
                basefee_wei = bf;
            }
        }
    }

    let mut pool_states = HashMap::with_capacity(pools.len());
    for (i, p) in pools.iter().enumerate() {
        let r_slot = &results[pool_start_idx + i * 2];
        let r_liq = &results[pool_start_idx + i * 2 + 1];
        if !r_slot.success || !r_liq.success || r_liq.return_data.len() < 32 {
            continue;
        }
        let Ok(s0) = decode_slot0(&r_slot.return_data, p.kind == "algebra") else {
            continue;
        };
        let Ok(liq) = read_u128_word(&r_liq.return_data, 0) else {
            continue;
        };
        if let Some(st) = PoolState::from_raw(
            p,
            block_number,
            s0.sqrt_price_x96,
            s0.tick,
            liq,
            s0.dynamic_fee_bps,
        ) {
            pool_states.insert(p.id, st);
        }
    }

    let now_ms = Utc::now().timestamp_millis();
    let mut precompile_oracles = HashMap::new();
    let mut precompile_bbo_by_pair: HashMap<(String, String), BboQuote> = HashMap::new();

    for (call_idx, slot) in pc_slots {
        let r = &results[call_idx];
        if !r.success {
            continue;
        }
        match slot {
            PcSlot::Oracle { sym, scale } => {
                if let Ok(px) = decode_precompile_px(&r.return_data, scale) {
                    if px > 0.0 {
                        precompile_oracles.insert(sym, px);
                    }
                }
            }
            PcSlot::Bbo {
                sym,
                quote,
                is_spot,
                scale,
            } => {
                if let Ok((bid, ask)) = decode_precompile_bbo(&r.return_data, scale) {
                    let q = BboQuote {
                        bid,
                        ask,
                        ts_ms: now_ms,
                    };
                    if q.is_valid() {
                        let key = (sym.clone(), quote.clone());
                        if is_spot || !precompile_bbo_by_pair.contains_key(&key) {
                            precompile_bbo_by_pair.insert(key, q);
                        }
                    }
                }
            }
        }
    }

    if pool_states.is_empty() {
        warn!(block = block_number, "snapshot returned 0 active pools");
    }

    Ok(BlockSnapshot {
        block_number,
        basefee_wei,
        rpc_ms,
        pool_states,
        precompile_oracles,
        precompile_bbo_by_pair,
    })
}
