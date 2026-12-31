pub mod executor;
pub mod hypercore_ws;
pub mod lending_sync;
pub mod pool_sync;
mod reconcile;
pub mod rpc;
pub mod telemetry;

use anyhow::Result;
use chrono::Utc;
use mev_core::arb::{
    build_usd_prices, scan_atomic_dex_arbs_with_stats, scan_cross_layer_arbs_l2,
    scan_cross_layer_arbs_with_stats, NearMissStats, OpportunityKind,
};
use mev_core::config::ShadowConfig;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::executor::LiquidationExecutor;
use crate::hypercore_ws::{spawn_hypercore_ws, HyperCoreFeedState};
use crate::lending_sync::LendingScanner;
use crate::pool_sync::{sync_block_snapshot, verify_pool_token0_ordering};
use crate::rpc::{spawn_evm_ws_new_heads, EvmRpcClient, WsBlockHead};
use crate::telemetry::ShadowTelemetry;

pub async fn run_shadow_scanner(
    cfg: ShadowConfig,
    rpc_url: String,
    evm_ws_url: Option<String>,
    hc_ws_url: String,
    duration_secs: Option<u64>,
    live_mode: bool,
    private_key_opt: Option<String>,
) -> Result<()> {
    let pools = cfg.resolve_pools()?;
    let mut executor = LiquidationExecutor::new(&cfg, live_mode, private_key_opt.as_deref())?;
    let mode_label = if executor.is_live_armed() {
        "STAGE-1 LIVE LIQUIDATOR (ATOMIC FLASH-LIQ)"
    } else if cfg.execution.enabled {
        "STAGE-1 DRY-RUN SIMULATOR (eth_call ONLY, 0 GAS)"
    } else {
        "STAGE-0 SHADOW SCANNER (100% READ-ONLY, $0 CAPITAL)"
    };
    info!(
        pools = pools.len(),
        tokens = cfg.tokens.len(),
        precompiles = cfg.precompiles.len(),
        lending_protocols = cfg.lending.protocols.len(),
        rpc_mode = if evm_ws_url.is_some() { "WSS+HTTP" } else { "HTTP-Multicall3" },
        mode = mode_label,
        "starting HyperEVM MEV & Liquidation Engine"
    );

    let rpc = EvmRpcClient::new(
        rpc_url.clone(),
        &cfg.network.multicall3_address,
        cfg.network.rpc_timeout_ms,
    )?;
    let cold_rpc_url = cfg
        .network
        .cold_rpc_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .unwrap_or(rpc_url);
    let cold_rpc = EvmRpcClient::new(
        cold_rpc_url,
        &cfg.network.multicall3_address,
        cfg.network.rpc_timeout_ms.max(12_000),
    )?;
    let has_cold_split = cfg
        .network
        .cold_rpc_url
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if cold_rpc.rpc_url() != rpc.rpc_url() {
        executor.set_backup_broadcast_rpc(cold_rpc.clone());
    }
    let lean_liq_only =
        cfg.scanner.eval_sizes_usd.is_empty() && cfg.network.pool_refresh_interval_secs > 0;
    info!(
        chain = %cfg.network.chain_name,
        lean_liq_only = lean_liq_only,
        cold_rpc_split = has_cold_split,
        pool_refresh_secs = cfg.network.pool_refresh_interval_secs,
        hot_poll_secs = cfg.execution.hot_poll_interval_secs,
        hf_poll_secs = cfg.lending.hf_poll_interval_secs,
        logs_poll_secs = cfg.lending.logs_poll_interval_secs,
        "initialized RPC split & CU-saving cadence"
    );

    // 1. One-time startup verification of pool token0 ordering + Aave/Euler metadata pre-warm (on free cold_rpc)
    //    + HyperLiquidator owner/balance (on fast rpc)
    verify_pool_token0_ordering(&cold_rpc, &pools).await?;
    executor.startup_verify(&rpc).await?;
    executor
        .prewarm_aave_reserves(&cold_rpc, &cfg.lending.protocols)
        .await;
    executor
        .prewarm_euler_vaults(&cold_rpc, &cfg.lending.protocols)
        .await;

    // 2. Spawn live HyperCore L1 WebSocket BBO streamer when enabled (6-8ms RTT from Tokyo, $0 RPC cost!)
    let hc_state = Arc::new(RwLock::new(HyperCoreFeedState::default()));
    let _hc_handle = if cfg.network.hypercore_enabled && !cfg.precompiles.is_empty() {
        Some(spawn_hypercore_ws(
            hc_ws_url,
            cfg.precompiles.clone(),
            hc_state.clone(),
        ))
    } else {
        None
    };

    // 3. Optional EVM WSS newHeads push trigger (uses free `cold_ws_url` at $0 Alchemy CU!)
    let mut ws_head_rx: Option<mpsc::Receiver<WsBlockHead>> = if let Some(ws_url) = evm_ws_url {
        let (tx, rx) = mpsc::channel(64);
        let _ws_handle = spawn_evm_ws_new_heads(ws_url, tx);
        Some(rx)
    } else {
        None
    };

    let mut telemetry = ShadowTelemetry::new(&cfg.scanner.shadow_log_path)?;
    let mut lending = if cfg.lending.enabled {
        let mut l = LendingScanner::load(
            cfg.network.chain_id,
            &cfg.lending,
            &cfg.tokens,
            &cfg.scanner.borrowers_store_path,
            &cfg.network.multicall3_address,
        )?;
        let liq_opt = if cfg.execution.liquidator_contract.trim().is_empty() {
            None
        } else {
            Some(cfg.execution.liquidator_contract.as_str())
        };
        l.set_liquidator_address(liq_opt);
        Some(l)
    } else {
        None
    };

    // Dynamically monitor every configured HyperCore WS asset for <250ms price-shock wakeups
    let mut shock_watch_assets: Vec<String> = Vec::new();
    for pc in &cfg.precompiles {
        if pc.quote == "USDC" && !shock_watch_assets.contains(&pc.symbol) {
            shock_watch_assets.push(pc.symbol.clone());
        }
    }
    if shock_watch_assets.is_empty() {
        shock_watch_assets = vec!["HYPE".into(), "BTC".into(), "ETH".into()];
    }

    let started = Instant::now();
    let mut last_summary = Instant::now();
    let mut last_pool_refresh: Option<Instant> = None;
    let mut cached_snap: Option<crate::pool_sync::BlockSnapshot> = None;
    let mut last_synced_block: u64 = 0;
    let mut last_basefee_wei: u64 = 0;
    let mut last_oracle_snapshot: HashMap<String, f64> = HashMap::new();
    let poll_dur = Duration::from_millis(cfg.network.poll_interval_ms);
    let summary_dur = Duration::from_secs(cfg.scanner.summary_interval_secs);

    // Wait briefly so HyperCore WS connects before first snapshot
    tokio::time::sleep(Duration::from_millis(600)).await;

    loop {
        if let Some(limit) = duration_secs {
            if started.elapsed() >= Duration::from_secs(limit) {
                info!("shadow run duration {}s reached, flushing summary...", limit);
                break;
            }
        }

        // Trigger on either WSS newHead or lightweight local timer (pure RAM when lean_liq_only!).
        // Never block longer than `poll_dur` (250ms) so HyperCore WS shocks always preempt promptly.
        let mut ws_latest_head: Option<WsBlockHead> = None;
        let should_exit = tokio::select! {
            _ = tokio::signal::ctrl_c() => true,
            head_opt = async {
                if let Some(rx) = ws_head_rx.as_mut() {
                    if let Ok(Some(mut latest)) = tokio::time::timeout(poll_dur, rx.recv()).await {
                        while let Ok(newer) = rx.try_recv() {
                            if newer.number >= latest.number {
                                latest = newer;
                            }
                        }
                        Some(latest)
                    } else {
                        None
                    }
                } else {
                    tokio::time::sleep(poll_dur).await;
                    None
                }
            } => {
                ws_latest_head = head_opt;
                false
            }
        };
        if should_exit {
            info!("shutdown signal received, flushing shadow telemetry...");
            break;
        }
        let ws_new_head = if let Some(h) = ws_latest_head {
            let is_new = h.number > last_synced_block;
            last_synced_block = last_synced_block.max(h.number);
            if let Some(bf) = h.base_fee_per_gas {
                if bf > 0 {
                    last_basefee_wei = bf;
                }
            }
            is_new
        } else {
            false
        };

        // Sync DEX pools every block ONLY when Track A is enabled; in lean liquidation-only mode,
        // refresh pools every `pool_refresh_interval_secs` on FREE `cold_rpc` (+ on-demand on fast `rpc` right before execution!).
        let pool_due = if !lean_liq_only {
            true
        } else {
            cached_snap.is_none()
                || last_pool_refresh
                    .map(|t| t.elapsed() >= Duration::from_secs(cfg.network.pool_refresh_interval_secs))
                    .unwrap_or(true)
        };
        if pool_due {
            let pool_rpc = if lean_liq_only { &cold_rpc } else { &rpc };
            match sync_block_snapshot(pool_rpc, &cfg, &pools).await {
                Ok(s) => {
                    if !lean_liq_only && s.block_number <= last_synced_block {
                        continue;
                    }
                    last_synced_block = last_synced_block.max(s.block_number);
                    last_basefee_wei = s.basefee_wei;
                    last_pool_refresh = Some(Instant::now());
                    cached_snap = Some(s);
                }
                Err(e) => {
                    warn!("block snapshot error: {:#}", e);
                    telemetry.record_rpc_error();
                    if cached_snap.is_none() {
                        tokio::time::sleep(Duration::from_millis(500)).await;
                        continue;
                    }
                }
            }
        }
        let Some(ref snap) = cached_snap else {
            continue;
        };

        let now_ms = Utc::now().timestamp_millis();
        let (ws_bbos, ws_l2s, ws_msgs, ws_age_ms) = {
            let guard = hc_state.read();
            let age = if guard.last_msg_ts_ms > 0 {
                (now_ms - guard.last_msg_ts_ms).max(0)
            } else {
                -1
            };
            (
                guard.bbo_by_pair.clone(),
                guard.l2_by_pair.clone(),
                guard.msg_count,
                age,
            )
        };

        // Build USD reference prices (prefer live HyperCore WS mids, fallback to precompile oracles)
        let mut ref_oracles = snap.precompile_oracles.clone();
        for ((sym, quote), q) in &ws_bbos {
            if quote == "USDC" && q.is_valid() {
                ref_oracles.insert(sym.clone(), q.mid());
            }
        }
        let usd_prices = build_usd_prices(&cfg.tokens, &pools, &snap.pool_states, &ref_oracles);

        // Track A1 & A2: Same-chain atomic DEX arbitrage (skipped when eval_sizes_usd is empty)
        let mut near_miss = NearMissStats::default();
        let mut all_opps = if !cfg.scanner.eval_sizes_usd.is_empty() {
            let mut ops = scan_atomic_dex_arbs_with_stats(
                snap.block_number,
                &pools,
                &snap.pool_states,
                &usd_prices,
                &cfg.scanner,
                &mut near_miss,
            );

            // Track A3 (Same-block Precompile BBO): zero clock skew baseline
            let a3_pc = scan_cross_layer_arbs_with_stats(
                snap.block_number,
                &pools,
                &snap.pool_states,
                &usd_prices,
                &snap.precompile_bbo_by_pair,
                OpportunityKind::CrossLayerPrecompile,
                "PC",
                &cfg.scanner,
                &mut near_miss.best_a3_pc_net_bps,
            );
            ops.extend(a3_pc);

            // Track A3 (Live HyperCore WS L2 Orderbook): true Tokyo 6-8ms edge sized by real 20-level L2 depth!
            if ws_age_ms >= 0 && ws_age_ms < 5000 {
                let a3_ws = scan_cross_layer_arbs_l2(
                    snap.block_number,
                    &pools,
                    &snap.pool_states,
                    &usd_prices,
                    &ws_bbos,
                    Some(&ws_l2s),
                    OpportunityKind::CrossLayerWs,
                    "WS",
                    &cfg.scanner,
                    &mut near_miss.best_a3_ws_net_bps,
                );
                ops.extend(a3_ws);
            }
            ops
        } else {
            Vec::new()
        };
        let _ = &mut all_opps;

        if !lean_liq_only {
            telemetry.record_block(snap.block_number, snap.rpc_ms, &all_opps, &near_miss);
        }

        // Track B: Lending borrower discovery + HF monitoring (per-asset HyperCore shock trigger)
        if let Some(lender) = lending.as_mut() {
            let mut shocked_assets: Vec<String> = Vec::new();
            for key in &shock_watch_assets {
                if let Some(&cur) = ref_oracles.get(key.as_str()) {
                    if cur <= 0.0 || !cur.is_finite() {
                        continue;
                    }
                    match last_oracle_snapshot.get(key.as_str()).copied() {
                        Some(prev) if prev > 0.0 => {
                            let pct = ((cur - prev).abs() / prev) * 100.0;
                            if pct >= cfg.lending.oracle_shock_trigger_pct {
                                // Only update the shocked asset's baseline so noisy altcoins (VVV/ZEC)
                                // never reset BTC/ETH drift tracking!
                                last_oracle_snapshot.insert(key.clone(), cur);
                                shocked_assets.push(key.clone());
                                info!(
                                    asset = %key,
                                    prev = prev,
                                    cur = cur,
                                    pct = format!("{:.2}%", pct),
                                    "HyperCore price shock detected -> checking relevant Track B hot targets"
                                );
                            }
                        }
                        _ => {
                            last_oracle_snapshot.insert(key.clone(), cur);
                        }
                    }
                }
            }

            let detect_t0 = Instant::now();
            match lender
                .tick(
                    &rpc,
                    &cold_rpc,
                    last_synced_block,
                    ws_new_head,
                    &shocked_assets,
                    &usd_prices,
                    cfg.execution.trigger_hf_threshold,
                    cfg.execution.hot_watch_hf_threshold,
                    cfg.execution.hot_poll_interval_secs,
                    cfg.network.cold_chunk_delay_ms,
                    &mut telemetry,
                )
                .await
            {
                Ok(outcome) => {
                    if let Some(b) = outcome.hot_block_number {
                        last_synced_block = last_synced_block.max(b);
                    }
                    if let Some(bf) = outcome.hot_basefee_wei {
                        if bf > 0 {
                            last_basefee_wei = bf;
                        }
                    }
                    if lean_liq_only {
                        if let Some(ms) = outcome.hot_rpc_ms {
                            telemetry.record_block(last_synced_block, ms, &[], &near_miss);
                        }
                    }
                    if !outcome.actionable.is_empty()
                        && executor.has_eligible_actionable(&outcome.actionable)
                    {
                        // On-demand fresh pool snapshot on fast Alchemy right before execution
                        // (skip if already refreshed within 800ms during an active shock burst!).
                        let need_fresh_pools = lean_liq_only
                            && last_pool_refresh
                                .map(|t| t.elapsed() >= Duration::from_millis(800))
                                .unwrap_or(true);
                        let ps_t0 = Instant::now();
                        let (exec_blk, exec_bf, exec_pools, exec_usd) = if need_fresh_pools {
                            match sync_block_snapshot(&rpc, &cfg, &pools).await {
                                Ok(fresh) => {
                                    last_synced_block = last_synced_block.max(fresh.block_number);
                                    last_basefee_wei = fresh.basefee_wei;
                                    let fresh_usd = build_usd_prices(
                                        &cfg.tokens,
                                        &pools,
                                        &fresh.pool_states,
                                        &ref_oracles,
                                    );
                                    let ps = fresh.pool_states.clone();
                                    let blk = fresh.block_number;
                                    let bf = fresh.basefee_wei;
                                    cached_snap = Some(fresh);
                                    last_pool_refresh = Some(Instant::now());
                                    (blk, bf, ps, fresh_usd)
                                }
                                Err(e) => {
                                    warn!("on-demand fresh pool sync failed, using cached pools: {:#}", e);
                                    (
                                        last_synced_block,
                                        last_basefee_wei,
                                        snap.pool_states.clone(),
                                        usd_prices.clone(),
                                    )
                                }
                            }
                        } else {
                            (
                                last_synced_block.max(snap.block_number),
                                if last_basefee_wei > 0 { last_basefee_wei } else { snap.basefee_wei },
                                snap.pool_states.clone(),
                                usd_prices.clone(),
                            )
                        };
                        let pool_sync_ms = if need_fresh_pools {
                            ps_t0.elapsed().as_secs_f64() * 1000.0
                        } else {
                            0.0
                        };
                        executor
                            .handle_actionable(
                                &rpc,
                                exec_blk,
                                exec_bf,
                                &pools,
                                &exec_pools,
                                &exec_usd,
                                &outcome.actionable,
                                detect_t0,
                                pool_sync_ms,
                                &outcome.trigger_source,
                            )
                            .await;
                    }
                }
                Err(e) => {
                    warn!("lending scanner tick warning: {:#}", e);
                }
            }
        }

        if last_summary.elapsed() >= summary_dur {
            let lending_stats = lending.as_ref().map(|l| l.stats());
            let native_px = usd_prices
                .get(&cfg.network.native_token_symbol)
                .copied()
                .or_else(|| ref_oracles.get(&cfg.network.native_token_symbol).copied())
                .or_else(|| ref_oracles.get("HYPE").copied())
                .unwrap_or(0.0);
            telemetry.emit_summary(
                last_synced_block,
                cached_snap.as_ref().map(|s| s.pool_states.len()).unwrap_or(pools.len()),
                ws_msgs,
                ws_age_ms,
                native_px,
                lending_stats,
            );
            last_summary = Instant::now();
        }
    }

    // Final flush on graceful exit
    let (ws_msgs, ws_age_ms) = {
        let g = hc_state.read();
        let age = if g.last_msg_ts_ms > 0 {
            (Utc::now().timestamp_millis() - g.last_msg_ts_ms).max(0)
        } else {
            -1
        };
        (g.msg_count, age)
    };
    let lending_stats = lending.as_ref().map(|l| l.stats());
    if let Some(lender) = lending.as_ref() {
        let _ = lender.save();
    }
    telemetry.flush_active_routes(last_synced_block);
    telemetry.emit_summary(
        last_synced_block,
        pools.len(),
        ws_msgs,
        ws_age_ms,
        last_oracle_snapshot
            .get(&cfg.network.native_token_symbol)
            .copied()
            .or_else(|| last_oracle_snapshot.get("HYPE").copied())
            .unwrap_or(0.0),
        lending_stats,
    );

    Ok(())
}
