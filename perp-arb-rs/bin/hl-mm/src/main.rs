mod config;
mod quoter;
mod sim;
mod state;

use anyhow::{anyhow, Result};
use arb_core::{now_ms, now_us, OrderStatus, Side, VenueId};
use arb_venues::binance::BinanceFuturesLeader;
use arb_venues::hyperliquid::signer::HlSigner;
use arb_venues::hyperliquid::HyperliquidAdapter;
use arb_venues::traits::{
    ExchangeAdapter, MakerOrderReq, MarketEvent, ModifyOrderReq, PrivateEvent, SharedBooks,
    SharedSpecs, TakerOrderReq,
};
use clap::Parser;
use config::{MmConfig, TrackConfig};
use parking_lot::RwLock;
use quoter::{compute_quote, needs_requote, QuoteSideTarget, SymbolSignalState, TrackKind};
use sim::{MarkoutTracker, ShadowOrder, ShadowOrders};
use state::{
    append_jsonl, cst_day_key, write_json_atomic, EquityLogRecord, FillLogRecord, MmStateSnapshot,
    QuotaSnapshotJson, SymbolLedger, SymbolSnapshotJson, TrackSummaryJson,
};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

#[derive(Parser, Debug)]
#[command(
    name = "hl-mm",
    about = "Hyperliquid Pure-Maker MM Engine v2 (0x215df04b io-maker + 0x7ec66f20 alt/xyz Spike-Catcher)"
)]
struct Args {
    #[arg(long, default_value = "config/mm.toml")]
    config: PathBuf,
    /// Enable LIVE trading (requires isolated MM_HL_PRIVATE_KEY & MM_HL_ACCOUNT_ADDRESS)
    #[arg(long, default_value_t = false)]
    live: bool,
    /// Explicit Shadow Mode flag (default when --live is not passed)
    #[arg(long, default_value_t = false)]
    shadow: bool,
}

#[derive(Debug, Clone)]
struct LiveRestingOrder {
    order_id: String,
    cloid: String,
    price: f64,
    qty: f64,
    #[allow(dead_code)]
    reduce_only: bool,
}

#[derive(Debug, Default, Clone)]
struct LiveOrders {
    bid: Option<LiveRestingOrder>,
    ask: Option<LiveRestingOrder>,
    last_action_ms: i64,
}

#[derive(Debug, Clone)]
struct SymbolMeta {
    key: String,
    symbol: String,
    track: TrackKind,
    maker_venue: VenueId,
    /// External leader `(venue, leader_symbol)`; `None` means self-anchored robust micro-EMA (`xyz-spike`).
    leader: Option<(VenueId, String)>,
}

#[derive(Default)]
struct QuotaState {
    live_polled: bool,
    hl_used: u64,
    hl_cap: u64,
    hl_cum_vlm_usd: f64,
    throttled: bool,
    paused_entries: bool,
}

fn sym_key(venue: VenueId, sym: &str) -> String {
    format!("{}:{}", venue, sym)
}

fn track_cfg(cfg: &MmConfig, tk: TrackKind) -> &TrackConfig {
    match tk {
        TrackKind::IoMaker => &cfg.track_io,
        TrackKind::AltSpike => &cfg.track_alt,
        TrackKind::XyzSpike => &cfg.track_xyz,
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::from_path("/root/code/entropy/.env");
    let _ = dotenvy::dotenv();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    let is_live = args.live && !args.shadow;
    let mode_str = if is_live { "live" } else { "shadow" };

    let cfg = MmConfig::load(&args.config)?;
    info!(
        "=== hl-mm v2 starting | mode={} | io_maker={}({}) | alt_spike={}({}) | xyz_spike={}({}) ===",
        mode_str,
        cfg.track_io.enabled,
        cfg.track_io.symbols.len(),
        cfg.track_alt.enabled,
        cfg.track_alt.symbols.len(),
        cfg.track_xyz.enabled,
        cfg.track_xyz.symbols.len(),
    );

    // Strict wallet isolation: `--live` ONLY accepts dedicated MM_HL_PRIVATE_KEY + MM_HL_ACCOUNT_ADDRESS
    let signer: Option<Arc<HlSigner>> = if is_live {
        let pk = std::env::var("MM_HL_PRIVATE_KEY").map_err(|_| {
            anyhow!("Refusing --live start: MM_HL_PRIVATE_KEY not set (dedicated MM wallet required)")
        })?;
        let acct = std::env::var("MM_HL_ACCOUNT_ADDRESS").map_err(|_| {
            anyhow!("Refusing --live start: MM_HL_ACCOUNT_ADDRESS not set (dedicated MM wallet required)")
        })?;
        if pk.trim().is_empty() || acct.trim().is_empty() {
            return Err(anyhow!("MM_HL_PRIVATE_KEY or MM_HL_ACCOUNT_ADDRESS is empty"));
        }
        let s = HlSigner::from_hex(&pk, Some(acct.trim()), true)?;
        info!(
            "[hl-mm] LIVE signer loaded (isolated account: {}...{})",
            &s.query_address[..6.min(s.query_address.len())],
            &s.query_address[s.query_address.len().saturating_sub(4)..]
        );
        Some(Arc::new(s))
    } else {
        info!("[hl-mm] SHADOW v2 mode active — real trade-tape fills only, zero HL write quota");
        None
    };

    let books: SharedBooks = Arc::new(RwLock::new(HashMap::new()));
    let specs: SharedSpecs = Arc::new(RwLock::new(HashMap::new()));

    // Instantiate adapters
    let io_adapter = if cfg.track_io.enabled {
        Some(Arc::new(
            HyperliquidAdapter::new(
                VenueId::EntropyIo,
                "io".to_string(),
                signer.clone(),
                Arc::clone(&books),
                Arc::clone(&specs),
            )
            .with_public_trades(true),
        ))
    } else {
        None
    };

    // Single shared `hl-xyz` adapter serves BOTH Track 1 Leader AND Track 3 (`xyz-spike`) Maker!
    let xyz_adapter = if cfg.track_io.enabled || cfg.track_xyz.enabled {
        Some(Arc::new(
            HyperliquidAdapter::new(
                VenueId::HlXyz,
                "xyz".to_string(),
                if cfg.track_xyz.enabled { signer.clone() } else { None },
                Arc::clone(&books),
                Arc::clone(&specs),
            )
            .with_spot_in_equity(false)
            .with_public_trades(cfg.track_xyz.enabled),
        ))
    } else {
        None
    };

    let hl_main_adapter = if cfg.track_alt.enabled {
        Some(Arc::new(
            HyperliquidAdapter::new(
                VenueId::HlMain,
                String::new(),
                signer.clone(),
                Arc::clone(&books),
                Arc::clone(&specs),
            )
            .with_spot_in_equity(false)
            .with_public_trades(true),
        ))
    } else {
        None
    };

    let binance_leader = if cfg.track_alt.enabled {
        Some(Arc::new(BinanceFuturesLeader::new(
            Arc::clone(&books),
            Arc::clone(&specs),
        )))
    } else {
        None
    };

    // Merge all `xyz` symbols needed across Track 1 Leaders + Track 3 Makers
    let mut xyz_want: Vec<String> = Vec::new();
    let mut xyz_seen: HashSet<String> = HashSet::new();
    if cfg.track_io.enabled {
        for sym in &cfg.track_io.symbols {
            let su = sym.to_uppercase();
            let lsym = cfg
                .track_io
                .leader_overrides
                .get(&su)
                .map(|s| s.to_uppercase())
                .unwrap_or_else(|| su.clone());
            if xyz_seen.insert(lsym.clone()) {
                xyz_want.push(lsym);
            }
        }
    }
    if cfg.track_xyz.enabled {
        for sym in &cfg.track_xyz.symbols {
            let su = sym.to_uppercase();
            if xyz_seen.insert(su.clone()) {
                xyz_want.push(su);
            }
        }
    }
    let xyz_loaded: HashSet<String> = if let Some(xyz) = &xyz_adapter {
        let reqs: Vec<(String, Option<String>)> = xyz_want.iter().map(|s| (s.clone(), None)).collect();
        xyz.load_markets(&reqs).await?.into_iter().collect()
    } else {
        HashSet::new()
    };

    let mut symbol_metas: HashMap<String, SymbolMeta> = HashMap::new();
    let mut leader_to_keys: HashMap<(VenueId, String), Vec<String>> = HashMap::new();

    // Track 1: io-maker anchored to hl-xyz (supports ratio-normalized leader overrides like ANTH -> ANT)
    if let Some(io) = &io_adapter {
        let reqs: Vec<(String, Option<String>)> = cfg
            .track_io
            .symbols
            .iter()
            .map(|s| (s.to_uppercase(), None))
            .collect();
        let io_loaded: HashSet<String> = io.load_markets(&reqs).await?.into_iter().collect();
        for sym in &cfg.track_io.symbols {
            let su = sym.to_uppercase();
            let lsym = cfg
                .track_io
                .leader_overrides
                .get(&su)
                .map(|s| s.to_uppercase())
                .unwrap_or_else(|| su.clone());
            if io_loaded.contains(&su) && xyz_loaded.contains(&lsym) {
                let k = sym_key(VenueId::EntropyIo, &su);
                symbol_metas.insert(
                    k.clone(),
                    SymbolMeta {
                        key: k.clone(),
                        symbol: su.clone(),
                        track: TrackKind::IoMaker,
                        maker_venue: VenueId::EntropyIo,
                        leader: Some((VenueId::HlXyz, lsym.clone())),
                    },
                );
                leader_to_keys
                    .entry((VenueId::HlXyz, lsym))
                    .or_default()
                    .push(k);
            } else {
                warn!(
                    "[track_io] skipping {} (io_loaded={} xyz_leader={} loaded={})",
                    su,
                    io_loaded.contains(&su),
                    lsym,
                    xyz_loaded.contains(&lsym)
                );
            }
        }
    }

    // Track 2: alt-spike (HL Main outer-layer spike-catcher anchored to Binance Futures)
    if let (Some(hlm), Some(bn)) = (&hl_main_adapter, &binance_leader) {
        let reqs: Vec<(String, Option<String>)> = cfg
            .track_alt
            .symbols
            .iter()
            .map(|s| (s.to_uppercase(), None))
            .collect();
        let hlm_loaded: HashSet<String> = hlm.load_markets(&reqs).await?.into_iter().collect();
        let bn_loaded: HashSet<String> = bn.load_markets(&reqs).await?.into_iter().collect();
        for sym in &cfg.track_alt.symbols {
            let su = sym.to_uppercase();
            if hlm_loaded.contains(&su) && bn_loaded.contains(&su) {
                let k = sym_key(VenueId::HlMain, &su);
                symbol_metas.insert(
                    k.clone(),
                    SymbolMeta {
                        key: k.clone(),
                        symbol: su.clone(),
                        track: TrackKind::AltSpike,
                        maker_venue: VenueId::HlMain,
                        leader: Some((VenueId::BinanceF, su.clone())),
                    },
                );
                leader_to_keys
                    .entry((VenueId::BinanceF, su))
                    .or_default()
                    .push(k);
            } else {
                warn!(
                    "[track_alt] skipping {} (hl_main={} binance_f={})",
                    su,
                    hlm_loaded.contains(&su),
                    bn_loaded.contains(&su)
                );
            }
        }
    }

    // Track 3: xyz-spike (Trade.xyz HIP-3 0.30bp self-anchored thin-book spike-catcher)
    if cfg.track_xyz.enabled {
        for sym in &cfg.track_xyz.symbols {
            let su = sym.to_uppercase();
            if xyz_loaded.contains(&su) {
                let k = sym_key(VenueId::HlXyz, &su);
                symbol_metas.insert(
                    k.clone(),
                    SymbolMeta {
                        key: k,
                        symbol: su,
                        track: TrackKind::XyzSpike,
                        maker_venue: VenueId::HlXyz,
                        leader: None,
                    },
                );
            } else {
                warn!("[track_xyz] skipping {} (not found on xyz)", su);
            }
        }
    }

    if symbol_metas.is_empty() {
        return Err(anyhow!("No active symbols loaded across any track!"));
    }
    info!("[hl-mm] v2 loaded {} active Maker pairs across 3 tracks", symbol_metas.len());

    let mut start_capital = cfg.general.shadow_capital_usd;
    if is_live {
        if let Some(adp) = io_adapter.as_ref().or(hl_main_adapter.as_ref()).or(xyz_adapter.as_ref()) {
            if let Ok(snap) = adp.fetch_account_snapshot().await {
                if snap.equity_usd > 0.0 {
                    start_capital = snap.equity_usd;
                    info!("[hl-mm] LIVE HL equity=${:.2}", start_capital);
                }
            }
        }
    }

    // Spawn WS streams
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (market_tx, mut market_rx) = mpsc::unbounded_channel::<MarketEvent>();
    let (private_tx, mut private_rx) = mpsc::unbounded_channel::<PrivateEvent>();

    if let Some(io) = &io_adapter {
        io.spawn_ws(
            market_tx.clone(),
            if is_live { Some(private_tx.clone()) } else { None },
            shutdown_rx.clone(),
        );
    }
    if let Some(xyz) = &xyz_adapter {
        xyz.spawn_ws(
            market_tx.clone(),
            if is_live && cfg.track_xyz.enabled { Some(private_tx.clone()) } else { None },
            shutdown_rx.clone(),
        );
    }
    if let Some(hlm) = &hl_main_adapter {
        hlm.spawn_ws(
            market_tx.clone(),
            if is_live { Some(private_tx.clone()) } else { None },
            shutdown_rx.clone(),
        );
    }
    if let Some(bn) = &binance_leader {
        bn.spawn_ws(market_tx.clone(), shutdown_rx.clone());
    }

    let started_ts_ms = now_ms();
    let mut ledgers: HashMap<String, SymbolLedger> = HashMap::new();
    let mut signals: HashMap<String, SymbolSignalState> = HashMap::new();
    let mut shadow_orders: HashMap<String, ShadowOrders> = HashMap::new();
    let mut live_orders: HashMap<String, LiveOrders> = HashMap::new();
    for meta in symbol_metas.values() {
        let leader_lbl = match &meta.leader {
            Some((v, lsym)) if lsym != &meta.symbol => format!("{}:{}", v.as_str(), lsym),
            Some((v, _)) => v.as_str().to_string(),
            None => "self-ema".to_string(),
        };
        ledgers.insert(
            meta.key.clone(),
            SymbolLedger::new(
                meta.symbol.clone(),
                meta.track,
                meta.maker_venue.as_str(),
                &leader_lbl,
            ),
        );
        signals.insert(meta.key.clone(), SymbolSignalState::default());
        shadow_orders.insert(meta.key.clone(), ShadowOrders::default());
        live_orders.insert(meta.key.clone(), LiveOrders::default());
    }

    let mut markouts = MarkoutTracker::default();
    let mut quota = QuotaState::default();
    let mut peak_net_pnl_usd = 0.0f64;
    let mut max_drawdown_usd = 0.0f64;
    let mut cur_day = cst_day_key(started_ts_ms);
    let mut day_start_net_pnl_usd = 0.0f64;
    let mut daily_halted = false;
    let mut halt_reason: Option<String> = None;

    let state_path = PathBuf::from(&cfg.general.state_path);
    let fills_path = PathBuf::from(&cfg.general.fills_path);
    let equity_path = PathBuf::from(&cfg.general.equity_path);

    let mut watchdog_iv = tokio::time::interval(Duration::from_millis(250));
    let mut flush_iv = tokio::time::interval(Duration::from_millis(cfg.general.state_flush_interval_ms.max(500)));
    let mut status_iv = tokio::time::interval(Duration::from_secs(cfg.general.status_log_interval_sec.max(10)));
    let mut equity_iv = tokio::time::interval(Duration::from_secs(cfg.general.equity_flush_interval_sec.max(15)));
    let mut quota_iv = tokio::time::interval(Duration::from_secs(cfg.quota.poll_interval_sec.max(5)));

    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    #[allow(clippy::too_many_arguments)]
    async fn evaluate_symbol(
        key: &str,
        now: i64,
        is_live: bool,
        mode_str: &str,
        cfg: &MmConfig,
        meta: &SymbolMeta,
        books: &SharedBooks,
        specs: &SharedSpecs,
        io_adapter: &Option<Arc<HyperliquidAdapter>>,
        hl_main_adapter: &Option<Arc<HyperliquidAdapter>>,
        xyz_adapter: &Option<Arc<HyperliquidAdapter>>,
        ledgers: &mut HashMap<String, SymbolLedger>,
        signals: &mut HashMap<String, SymbolSignalState>,
        shadow_orders: &mut HashMap<String, ShadowOrders>,
        live_orders: &mut HashMap<String, LiveOrders>,
        markouts: &mut MarkoutTracker,
        quota: &QuotaState,
        daily_halted: bool,
        fills_path: &Path,
    ) {
        let (maker_bbo, leader_bbo_opt) = {
            let b = books.read();
            let mb = b
                .get(&(meta.maker_venue, meta.symbol.clone()))
                .and_then(|bk| bk.bbo());
            let lb = match &meta.leader {
                Some((lv, lsym)) => b.get(&(*lv, lsym.clone())).and_then(|bk| bk.bbo()),
                None => None,
            };
            (mb, lb)
        };
        let Some(maker_bbo) = maker_bbo else {
            return;
        };
        if meta.leader.is_some() && leader_bbo_opt.is_none() {
            return;
        }

        let now_u = now_us();
        let stale_us = cfg.risk.max_book_stale_ms * 1000;
        let leader_stale = leader_bbo_opt
            .map(|lb| now_u - lb.last_update_us > stale_us)
            .unwrap_or(false);
        if now_u - maker_bbo.last_update_us > stale_us || leader_stale {
            if let Some(l) = ledgers.get_mut(key) {
                l.status_note = "stale_book".into();
                l.quote_bid = None;
                l.quote_ask = None;
            }
            if !is_live {
                if let Some(so) = shadow_orders.get_mut(key) {
                    so.bid = None;
                    so.ask = None;
                }
            }
            return;
        }
        let Some(spec) = specs.read().get(&(meta.maker_venue, meta.symbol.clone())).cloned() else {
            return;
        };
        let tcfg = track_cfg(cfg, meta.track);

        // Optional strict book cross (default FALSE in v2 -> pure trade-tape ground truth!)
        if !is_live && cfg.shadow.allow_strict_book_cross {
            let fill_opt = shadow_orders
                .get_mut(key)
                .and_then(|so| so.on_book_cross(&maker_bbo, now, cfg.shadow.order_latency_ms, spec.maker_fee_bps));
            if let Some(sf) = fill_opt {
                if let Some(sig) = signals.get_mut(key) {
                    sig.record_fill_cooldown(sf.side, now, tcfg.post_fill_cooldown_ms);
                }
                if let Some(l) = ledgers.get_mut(key) {
                    l.last_maker_mid = maker_bbo.mid;
                    let (rpnl, fee_usd, hold_s) =
                        l.apply_fill(sf.side, sf.price, sf.qty, sf.fee_bps, sf.is_taker, now);
                    markouts.push(key.to_string(), sf.side, sf.price, now);
                    let _ = append_jsonl(
                        fills_path,
                        &FillLogRecord {
                            ts_ms: now,
                            mode: mode_str,
                            track: meta.track.as_str(),
                            symbol: &meta.symbol,
                            venue: meta.maker_venue.as_str(),
                            side: if sf.side == Side::Buy { "BUY" } else { "SELL" },
                            price: sf.price,
                            qty: sf.qty,
                            notional_usd: sf.price * sf.qty,
                            fee_bps: sf.fee_bps,
                            fee_usd,
                            is_taker: sf.is_taker,
                            trigger: sf.trigger,
                            rpnl_usd: rpnl,
                            hold_sec: hold_s,
                            pos_after: l.qty,
                        },
                    );
                }
            }
        }

        let total_gross: f64 = ledgers
            .values()
            .map(|l| (l.qty * l.last_maker_mid).abs())
            .sum();

        let pos = ledgers.get(key).map(|l| l.pos_view()).unwrap_or_default();
        let sig = signals.get(key).cloned().unwrap_or_default();

        let dec = compute_quote(
            now,
            &maker_bbo,
            leader_bbo_opt.as_ref(),
            &spec,
            &sig,
            pos,
            total_gross,
            quota.paused_entries,
            daily_halted,
            tcfg,
            &cfg.risk,
        );

        if let Some(l) = ledgers.get_mut(key) {
            l.last_maker_bid = maker_bbo.bid_px;
            l.last_maker_ask = maker_bbo.ask_px;
            l.last_maker_mid = maker_bbo.mid;
            l.last_spread_bps = maker_bbo.spread_bps;
            l.last_leader_mid = leader_bbo_opt
                .map(|lb| lb.microprice)
                .unwrap_or(dec.fair_px);
            l.last_fair_px = dec.fair_px;
            l.last_basis_bps = dec.basis_bps;
            l.last_vol_bps = dec.vol_bps;
            l.status_note = dec.status_note.to_string();
        }

        // Urgent reducing-exit requote uses faster cadence than idle outer-net requote!
        let has_open_inv = pos.qty.abs() >= spec.min_base;
        let base_requote_ms = if has_open_inv {
            tcfg.min_requote_ms.min(500)
        } else {
            tcfg.min_requote_ms
        };
        let eff_min_requote_ms = if quota.throttled {
            ((base_requote_ms as f64) * cfg.quota.throttle_multiplier) as i64
        } else {
            base_requote_ms
        };
        let eff_deadband_bps = if has_open_inv {
            tcfg.requote_deadband_bps.min(1.0)
        } else {
            tcfg.requote_deadband_bps
        };

        let adapter_opt = match meta.maker_venue {
            VenueId::EntropyIo => io_adapter.as_ref(),
            VenueId::HlMain => hl_main_adapter.as_ref(),
            VenueId::HlXyz => xyz_adapter.as_ref(),
            _ => None,
        };

        // Extreme hard-stop flatten
        if let Some((close_side, close_qty, slip_px)) = dec.emergency_flatten {
            if !is_live {
                if let Some(so) = shadow_orders.get_mut(key) {
                    so.bid = None;
                    so.ask = None;
                }
                let exec_px = match close_side {
                    Side::Sell => maker_bbo.bid_px,
                    Side::Buy => maker_bbo.ask_px,
                };
                if let Some(sig) = signals.get_mut(key) {
                    sig.record_fill_cooldown(close_side, now, tcfg.post_fill_cooldown_ms);
                    sig.record_hard_stop(now, cfg.risk.hard_stop_cooldown_sec);
                }
                if let Some(l) = ledgers.get_mut(key) {
                    l.sim_requests += 1;
                    l.quote_bid = None;
                    l.quote_ask = None;
                    let (rpnl, fee_usd, hold_s) = l.apply_fill(
                        close_side,
                        exec_px,
                        close_qty,
                        spec.taker_fee_bps,
                        true,
                        now,
                    );
                    markouts.push(key.to_string(), close_side, exec_px, now);
                    let _ = append_jsonl(
                        fills_path,
                        &FillLogRecord {
                            ts_ms: now,
                            mode: mode_str,
                            track: meta.track.as_str(),
                            symbol: &meta.symbol,
                            venue: meta.maker_venue.as_str(),
                            side: if close_side == Side::Buy { "BUY" } else { "SELL" },
                            price: exec_px,
                            qty: close_qty,
                            notional_usd: exec_px * close_qty,
                            fee_bps: spec.taker_fee_bps,
                            fee_usd,
                            is_taker: true,
                            trigger: dec.status_note,
                            rpnl_usd: rpnl,
                            hold_sec: hold_s,
                            pos_after: l.qty,
                        },
                    );
                }
            } else if cfg.risk.allow_emergency_ioc {
                if let Some(sig) = signals.get_mut(key) {
                    sig.record_fill_cooldown(close_side, now, tcfg.post_fill_cooldown_ms);
                    sig.record_hard_stop(now, cfg.risk.hard_stop_cooldown_sec);
                }
                if let Some(adp) = adapter_opt {
                    let lo = live_orders.entry(key.to_string()).or_default();
                    let mut cancels = Vec::new();
                    if let Some(b) = lo.bid.take() {
                        cancels.push((meta.symbol.clone(), b.cloid));
                    }
                    if let Some(a) = lo.ask.take() {
                        cancels.push((meta.symbol.clone(), a.cloid));
                    }
                    if !cancels.is_empty() {
                        let _ = adp.batch_cancel_by_cloid(cancels).await;
                    }
                    let req = TakerOrderReq {
                        symbol: meta.symbol.clone(),
                        side: close_side,
                        qty: close_qty,
                        limit_px: slip_px,
                        reduce_only: true,
                        client_order_id: adp.next_cloid(),
                        is_hedge_priority: true,
                    };
                    let out = adp.send_taker_ioc(req).await;
                    warn!(
                        "[hl-mm] LIVE emergency flatten {} {:?} qty={} status={:?}",
                        key, close_side, close_qty, out.status
                    );
                }
            }
            return;
        }

        // SHADOW execution path
        if !is_live {
            let so = shadow_orders.entry(key.to_string()).or_default();
            let mut action_sent = false;
            let mut pulled_toxic = false;

            if dec.bid.is_none() && so.bid.is_some() {
                if dec.urgent_cancel_bid || now - so.last_action_ms >= eff_min_requote_ms {
                    so.bid = None;
                    action_sent = true;
                    if dec.urgent_cancel_bid {
                        pulled_toxic = true;
                    }
                }
            }
            if dec.ask.is_none() && so.ask.is_some() {
                if dec.urgent_cancel_ask || now - so.last_action_ms >= eff_min_requote_ms {
                    so.ask = None;
                    action_sent = true;
                    if dec.urgent_cancel_ask {
                        pulled_toxic = true;
                    }
                }
            }

            let bid_needs = dec
                .bid
                .as_ref()
                .map(|t| match &so.bid {
                    None => now - so.last_action_ms >= eff_min_requote_ms || so.last_action_ms == 0 || t.reduce_only,
                    Some(r) => needs_requote(
                        r.price,
                        r.qty,
                        t,
                        so.last_action_ms,
                        now,
                        eff_min_requote_ms,
                        eff_deadband_bps,
                    ),
                })
                .unwrap_or(false);

            let ask_needs = dec
                .ask
                .as_ref()
                .map(|t| match &so.ask {
                    None => now - so.last_action_ms >= eff_min_requote_ms || so.last_action_ms == 0 || t.reduce_only,
                    Some(r) => needs_requote(
                        r.price,
                        r.qty,
                        t,
                        so.last_action_ms,
                        now,
                        eff_min_requote_ms,
                        eff_deadband_bps,
                    ),
                })
                .unwrap_or(false);

            if bid_needs || ask_needs {
                if let Some(t) = dec.bid {
                    let keep_queue = so
                        .bid
                        .as_ref()
                        .filter(|r| (r.price - t.price).abs() <= 1e-12 && r.qty >= t.qty)
                        .map(|r| r.queue_ahead_qty);
                    let q_ahead = keep_queue.unwrap_or_else(|| {
                        ShadowOrders::estimate_queue_ahead(
                            Side::Buy,
                            t.price,
                            &maker_bbo,
                            cfg.shadow.join_queue_fraction,
                        )
                    });
                    so.bid = Some(ShadowOrder {
                        side: Side::Buy,
                        price: t.price,
                        qty: t.qty,
                        reduce_only: t.reduce_only,
                        placed_ts_ms: now,
                        queue_ahead_qty: q_ahead,
                    });
                }
                if let Some(t) = dec.ask {
                    let keep_queue = so
                        .ask
                        .as_ref()
                        .filter(|r| (r.price - t.price).abs() <= 1e-12 && r.qty >= t.qty)
                        .map(|r| r.queue_ahead_qty);
                    let q_ahead = keep_queue.unwrap_or_else(|| {
                        ShadowOrders::estimate_queue_ahead(
                            Side::Sell,
                            t.price,
                            &maker_bbo,
                            cfg.shadow.join_queue_fraction,
                        )
                    });
                    so.ask = Some(ShadowOrder {
                        side: Side::Sell,
                        price: t.price,
                        qty: t.qty,
                        reduce_only: t.reduce_only,
                        placed_ts_ms: now,
                        queue_ahead_qty: q_ahead,
                    });
                }
                action_sent = true;
            }

            if action_sent {
                so.last_action_ms = now;
                if let Some(l) = ledgers.get_mut(key) {
                    l.sim_requests += 1;
                    if pulled_toxic {
                        l.toxic_pulls += 1;
                    }
                }
            }
            if let Some(l) = ledgers.get_mut(key) {
                l.quote_bid = so.bid.as_ref().map(|o| o.price);
                l.quote_ask = so.ask.as_ref().map(|o| o.price);
            }
            return;
        }

        // LIVE execution path (batched ALO place/modify/cancel)
        let Some(adp) = adapter_opt else {
            return;
        };
        if !adp.is_ready_to_trade() {
            return;
        }
        let lo = live_orders.entry(key.to_string()).or_default();

        let mut cancel_items: Vec<(String, String)> = Vec::new();
        let mut pulled_toxic = false;
        if dec.bid.is_none() && lo.bid.is_some() {
            if dec.urgent_cancel_bid || now - lo.last_action_ms >= eff_min_requote_ms {
                if let Some(b) = lo.bid.take() {
                    cancel_items.push((meta.symbol.clone(), b.cloid));
                    if dec.urgent_cancel_bid {
                        pulled_toxic = true;
                    }
                }
            }
        }
        if dec.ask.is_none() && lo.ask.is_some() {
            if dec.urgent_cancel_ask || now - lo.last_action_ms >= eff_min_requote_ms {
                if let Some(a) = lo.ask.take() {
                    cancel_items.push((meta.symbol.clone(), a.cloid));
                    if dec.urgent_cancel_ask {
                        pulled_toxic = true;
                    }
                }
            }
        }
        if !cancel_items.is_empty() {
            let _ = adp.batch_cancel_by_cloid(cancel_items).await;
            lo.last_action_ms = now;
            if let Some(l) = ledgers.get_mut(key) {
                l.sim_requests += 1;
                if pulled_toxic {
                    l.toxic_pulls += 1;
                }
            }
        }

        let mut to_place: Vec<(Side, QuoteSideTarget, String)> = Vec::new();
        let mut to_modify: Vec<(Side, QuoteSideTarget, LiveRestingOrder, String)> = Vec::new();

        if let Some(t) = dec.bid {
            match &lo.bid {
                None => {
                    if now - lo.last_action_ms >= eff_min_requote_ms || lo.last_action_ms == 0 || t.reduce_only {
                        to_place.push((Side::Buy, t, adp.next_cloid()));
                    }
                }
                Some(r) => {
                    if needs_requote(
                        r.price,
                        r.qty,
                        &t,
                        lo.last_action_ms,
                        now,
                        eff_min_requote_ms,
                        eff_deadband_bps,
                    ) {
                        to_modify.push((Side::Buy, t, r.clone(), adp.next_cloid()));
                    }
                }
            }
        }
        if let Some(t) = dec.ask {
            match &lo.ask {
                None => {
                    if now - lo.last_action_ms >= eff_min_requote_ms || lo.last_action_ms == 0 || t.reduce_only {
                        to_place.push((Side::Sell, t, adp.next_cloid()));
                    }
                }
                Some(r) => {
                    if needs_requote(
                        r.price,
                        r.qty,
                        &t,
                        lo.last_action_ms,
                        now,
                        eff_min_requote_ms,
                        eff_deadband_bps,
                    ) {
                        to_modify.push((Side::Sell, t, r.clone(), adp.next_cloid()));
                    }
                }
            }
        }

        if !to_modify.is_empty() {
            let reqs: Vec<ModifyOrderReq> = to_modify
                .iter()
                .map(|(side, t, old, nc)| ModifyOrderReq {
                    symbol: meta.symbol.clone(),
                    order_id: old.order_id.clone(),
                    old_client_order_id: old.cloid.clone(),
                    new_client_order_id: nc.clone(),
                    side: *side,
                    new_price: t.price,
                    new_qty: t.qty,
                    reduce_only: t.reduce_only,
                })
                .collect();
            let outs = adp.batch_modify_maker(reqs).await;
            lo.last_action_ms = now;
            if let Some(l) = ledgers.get_mut(key) {
                l.sim_requests += 1;
            }
            for ((side, t, _old, nc), out) in to_modify.into_iter().zip(outs.into_iter()) {
                match out.status {
                    OrderStatus::Open => {
                        let rec = LiveRestingOrder {
                            order_id: out.order_id.unwrap_or_default(),
                            cloid: nc,
                            price: t.price,
                            qty: t.qty,
                            reduce_only: t.reduce_only,
                        };
                        if side == Side::Buy { lo.bid = Some(rec); } else { lo.ask = Some(rec); }
                    }
                    OrderStatus::WouldCross | OrderStatus::Rejected => {
                        if side == Side::Buy { lo.bid = None; } else { lo.ask = None; }
                    }
                    _ => {}
                }
            }
        }

        if !to_place.is_empty() {
            let reqs: Vec<MakerOrderReq> = to_place
                .iter()
                .map(|(side, t, cl)| MakerOrderReq {
                    symbol: meta.symbol.clone(),
                    side: *side,
                    price: t.price,
                    qty: t.qty,
                    reduce_only: t.reduce_only,
                    client_order_id: cl.clone(),
                })
                .collect();
            let outs = adp.batch_place_maker_alo(reqs).await;
            lo.last_action_ms = now;
            if let Some(l) = ledgers.get_mut(key) {
                l.sim_requests += 1;
            }
            for ((side, t, cl), out) in to_place.into_iter().zip(outs.into_iter()) {
                if out.status == OrderStatus::Open {
                    let rec = LiveRestingOrder {
                        order_id: out.order_id.unwrap_or_default(),
                        cloid: cl,
                        price: t.price,
                        qty: t.qty,
                        reduce_only: t.reduce_only,
                    };
                    if side == Side::Buy { lo.bid = Some(rec); } else { lo.ask = Some(rec); }
                }
            }
        }

        if let Some(l) = ledgers.get_mut(key) {
            l.quote_bid = lo.bid.as_ref().map(|o| o.price);
            l.quote_ask = lo.ask.as_ref().map(|o| o.price);
        }
    }

    let build_snapshot = |now: i64,
                          ledgers: &HashMap<String, SymbolLedger>,
                          quota: &QuotaState,
                          daily_pnl: f64,
                          max_dd: f64,
                          daily_halted: bool,
                          halt_reason: &Option<String>|
     -> MmStateSnapshot {
        let mut syms: Vec<SymbolSnapshotJson> = Vec::with_capacity(ledgers.len());
        let mut all_holds: Vec<f64> = Vec::new();
        let mut tot_rpnl = 0.0;
        let mut tot_upnl = 0.0;
        let mut tot_fees = 0.0;
        let mut tot_vol = 0.0;
        let mut tot_fills = 0u64;
        let mut tot_maker = 0u64;
        let mut tot_taker = 0u64;
        let mut tot_rt = 0u64;
        let mut tot_wins = 0u64;
        let mut tot_gross = 0.0;
        let mut tot_reqs = 0u64;
        let mut tot_toxic = 0u64;
        let mut m5_s = 0.0;
        let mut m5_c = 0u64;
        let mut m15_s = 0.0;
        let mut m15_c = 0u64;
        let mut m60_s = 0.0;
        let mut m60_c = 0u64;

        let mut keys: Vec<&String> = ledgers.keys().collect();
        keys.sort();
        for k in keys {
            let l = &ledgers[k];
            let upnl = l.unrealized_pnl_usd();
            let net = l.realized_pnl_usd + upnl - l.fees_usd;
            let not = (l.qty * l.last_maker_mid).abs();
            let hold_sec = if l.qty.abs() > 1e-12 && l.open_ts_ms > 0 {
                ((now - l.open_ts_ms).max(0) as f64) / 1000.0
            } else {
                0.0
            };
            let (p50, p95) = l.hold_percentiles();
            all_holds.extend(l.hold_secs.iter().copied());

            tot_rpnl += l.realized_pnl_usd;
            tot_upnl += upnl;
            tot_fees += l.fees_usd;
            tot_vol += l.volume_usd;
            tot_fills += l.fill_count;
            tot_maker += l.maker_fills;
            tot_taker += l.taker_fills;
            tot_rt += l.roundtrips;
            tot_wins += l.win_roundtrips;
            tot_gross += not;
            tot_reqs += l.sim_requests;
            tot_toxic += l.toxic_pulls;
            m5_s += l.markout.sum_5s_bps;
            m5_c += l.markout.cnt_5s;
            m15_s += l.markout.sum_15s_bps;
            m15_c += l.markout.cnt_15s;
            m60_s += l.markout.sum_60s_bps;
            m60_c += l.markout.cnt_60s;

            syms.push(SymbolSnapshotJson {
                key: k.clone(),
                symbol: l.symbol.clone(),
                track: l.track.as_str().to_string(),
                maker_venue: l.maker_venue.clone(),
                leader_venue: l.leader_venue.clone(),
                qty: l.qty,
                notional_usd: not,
                avg_entry_px: l.avg_entry_px,
                hold_sec,
                maker_bid: l.last_maker_bid,
                maker_ask: l.last_maker_ask,
                spread_bps: l.last_spread_bps,
                leader_mid: l.last_leader_mid,
                fair_px: l.last_fair_px,
                basis_bps: l.last_basis_bps,
                vol_bps: l.last_vol_bps,
                quote_bid: l.quote_bid,
                quote_ask: l.quote_ask,
                status: l.status_note.clone(),
                fill_count: l.fill_count,
                maker_fills: l.maker_fills,
                taker_fills: l.taker_fills,
                roundtrips: l.roundtrips,
                win_rate_pct: if l.roundtrips > 0 {
                    (l.win_roundtrips as f64 / l.roundtrips as f64) * 100.0
                } else {
                    0.0
                },
                volume_usd: l.volume_usd,
                realized_pnl_usd: l.realized_pnl_usd,
                unrealized_pnl_usd: upnl,
                fees_usd: l.fees_usd,
                net_pnl_usd: net,
                markout_5s_bps: l.markout.mean_5s(),
                markout_15s_bps: l.markout.mean_15s(),
                markout_60s_bps: l.markout.mean_60s(),
                hold_p50_sec: p50,
                hold_p95_sec: p95,
                sim_requests: l.sim_requests,
                toxic_pulls: l.toxic_pulls,
                trades_seen: l.trades_seen,
            });
        }

        let summarize_track = |tk: TrackKind| -> TrackSummaryJson {
            let mut loaded = 0usize;
            let mut quoting = 0usize;
            let mut fills = 0u64;
            let mut mf = 0u64;
            let mut vol = 0.0;
            let mut rpnl = 0.0;
            let mut upnl = 0.0;
            let mut fees = 0.0;
            let mut gross = 0.0;
            let mut reqs = 0u64;
            let mut s5 = 0.0;
            let mut c5 = 0u64;
            let mut s15 = 0.0;
            let mut c15 = 0u64;
            let mut s60 = 0.0;
            let mut c60 = 0u64;
            for l in ledgers.values().filter(|x| x.track == tk) {
                loaded += 1;
                if l.quote_bid.is_some() || l.quote_ask.is_some() {
                    quoting += 1;
                }
                fills += l.fill_count;
                mf += l.maker_fills;
                vol += l.volume_usd;
                rpnl += l.realized_pnl_usd;
                upnl += l.unrealized_pnl_usd();
                fees += l.fees_usd;
                gross += (l.qty * l.last_maker_mid).abs();
                reqs += l.sim_requests;
                s5 += l.markout.sum_5s_bps;
                c5 += l.markout.cnt_5s;
                s15 += l.markout.sum_15s_bps;
                c15 += l.markout.cnt_15s;
                s60 += l.markout.sum_60s_bps;
                c60 += l.markout.cnt_60s;
            }
            TrackSummaryJson {
                track: tk.as_str().to_string(),
                symbols_loaded: loaded,
                symbols_quoting: quoting,
                fills,
                maker_ratio_pct: if fills > 0 { (mf as f64 / fills as f64) * 100.0 } else { 100.0 },
                volume_usd: vol,
                realized_pnl_usd: rpnl,
                unrealized_pnl_usd: upnl,
                fees_usd: fees,
                net_pnl_usd: rpnl + upnl - fees,
                gross_notional_usd: gross,
                markout_5s_bps: if c5 > 0 { s5 / c5 as f64 } else { 0.0 },
                markout_15s_bps: if c15 > 0 { s15 / c15 as f64 } else { 0.0 },
                markout_60s_bps: if c60 > 0 { s60 / c60 as f64 } else { 0.0 },
                sim_requests: reqs,
                reqs_per_dollar_vol: if vol > 1.0 { reqs as f64 / vol } else { 0.0 },
            }
        };

        let tracks = vec![
            summarize_track(TrackKind::IoMaker),
            summarize_track(TrackKind::AltSpike),
            summarize_track(TrackKind::XyzSpike),
        ];

        all_holds.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let (hp50, hp95) = if all_holds.is_empty() {
            (0.0, 0.0)
        } else {
            (
                all_holds[all_holds.len() / 2],
                all_holds[((all_holds.len() as f64 * 0.95) as usize).min(all_holds.len() - 1)],
            )
        };

        let total_net = tot_rpnl + tot_upnl - tot_fees;
        let usage_pct = if quota.hl_cap > 0 {
            (quota.hl_used as f64 / quota.hl_cap as f64) * 100.0
        } else {
            0.0
        };

        MmStateSnapshot {
            mode: mode_str.to_string(),
            updated_ts_ms: now,
            started_ts_ms,
            uptime_sec: (now - started_ts_ms) / 1000,
            capital_usd: start_capital,
            equity_usd: start_capital + total_net,
            total_net_pnl_usd: total_net,
            daily_net_pnl_usd: daily_pnl,
            max_drawdown_usd: max_dd,
            daily_halted,
            halt_reason: halt_reason.clone(),
            total_realized_pnl_usd: tot_rpnl,
            total_unrealized_pnl_usd: tot_upnl,
            total_fees_usd: tot_fees,
            total_volume_usd: tot_vol,
            total_fills: tot_fills,
            total_maker_fills: tot_maker,
            total_taker_fills: tot_taker,
            total_roundtrips: tot_rt,
            win_rate_pct: if tot_rt > 0 { (tot_wins as f64 / tot_rt as f64) * 100.0 } else { 0.0 },
            total_gross_notional_usd: tot_gross,
            overall_markout_5s_bps: if m5_c > 0 { m5_s / m5_c as f64 } else { 0.0 },
            overall_markout_15s_bps: if m15_c > 0 { m15_s / m15_c as f64 } else { 0.0 },
            overall_markout_60s_bps: if m60_c > 0 { m60_s / m60_c as f64 } else { 0.0 },
            hold_p50_sec: hp50,
            hold_p95_sec: hp95,
            total_toxic_pulls: tot_toxic,
            quota: QuotaSnapshotJson {
                live_polled: quota.live_polled,
                hl_used: quota.hl_used,
                hl_cap: quota.hl_cap,
                hl_cum_vlm_usd: quota.hl_cum_vlm_usd,
                usage_pct,
                throttled: quota.throttled,
                paused_entries: quota.paused_entries,
                session_requests: tot_reqs,
                session_reqs_per_dollar_vol: if tot_vol > 1.0 { tot_reqs as f64 / tot_vol } else { 0.0 },
            },
            tracks,
            symbols: syms,
        }
    };

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("[hl-mm] SIGINT received — shutting down cleanly");
                break;
            }
            _ = sigterm.recv() => {
                info!("[hl-mm] SIGTERM received — shutting down cleanly");
                break;
            }
            Some(ev) = market_rx.recv() => {
                let now = now_ms();
                match ev {
                    MarketEvent::BookUpdated { venue, symbol, .. } => {
                        // A. External Leader updated -> update toxic guard & re-evaluate mapped Maker symbols
                        if let Some(mapped_keys) = leader_to_keys.get(&(venue, symbol.clone())).cloned() {
                            let l_mid = books
                                .read()
                                .get(&(venue, symbol.clone()))
                                .and_then(|b| b.bbo())
                                .map(|b| b.microprice);
                            if let Some(lm) = l_mid {
                                for k in mapped_keys {
                                    if let Some(meta) = symbol_metas.get(&k) {
                                        let tcfg = track_cfg(&cfg, meta.track);
                                        if let Some(sig) = signals.get_mut(&k) {
                                            sig.on_leader_tick(lm, now, tcfg);
                                        }
                                        evaluate_symbol(
                                            &k, now, is_live, mode_str, &cfg, meta, &books, &specs,
                                            &io_adapter, &hl_main_adapter, &xyz_adapter,
                                            &mut ledgers, &mut signals, &mut shadow_orders,
                                            &mut live_orders, &mut markouts, &quota, daily_halted, &fills_path,
                                        ).await;
                                    }
                                }
                            }
                        }
                        // B. Maker book updated -> update ratio EWMA (or self robust EMA) & evaluate
                        let mk = sym_key(venue, &symbol);
                        if let Some(meta) = symbol_metas.get(&mk).cloned() {
                            let tcfg = track_cfg(&cfg, meta.track);
                            match &meta.leader {
                                Some((lv, lsym)) => {
                                    let (m_mid, l_mid) = {
                                        let b = books.read();
                                        let mm = b.get(&(meta.maker_venue, meta.symbol.clone())).and_then(|bk| bk.bbo()).map(|x| x.mid);
                                        let lm = b.get(&(*lv, lsym.clone())).and_then(|bk| bk.bbo()).map(|x| x.microprice);
                                        (mm, lm)
                                    };
                                    if let (Some(mm), Some(lm)) = (m_mid, l_mid) {
                                        if let Some(sig) = signals.get_mut(&mk) {
                                            sig.update_ratio(mm, lm, now, tcfg);
                                        }
                                    }
                                }
                                None => {
                                    let m_mid = books
                                        .read()
                                        .get(&(meta.maker_venue, meta.symbol.clone()))
                                        .and_then(|bk| bk.bbo())
                                        .map(|x| x.mid);
                                    if let Some(mm) = m_mid {
                                        if let Some(sig) = signals.get_mut(&mk) {
                                            sig.on_self_mid_tick(mm, now, tcfg);
                                        }
                                    }
                                }
                            }
                            evaluate_symbol(
                                &mk, now, is_live, mode_str, &cfg, &meta, &books, &specs,
                                &io_adapter, &hl_main_adapter, &xyz_adapter,
                                &mut ledgers, &mut signals, &mut shadow_orders,
                                &mut live_orders, &mut markouts, &quota, daily_halted, &fills_path,
                            ).await;
                        }
                    }
                    MarketEvent::Trade { venue, symbol, side, price, qty, ts_ms, .. } => {
                        // Drop HL WS initial historical trades snapshot
                        if ts_ms < started_ts_ms + 2_000 || now - ts_ms > 5_000 {
                            continue;
                        }
                        let mk = sym_key(venue, &symbol);
                        if let Some(meta) = symbol_metas.get(&mk).cloned() {
                            if let Some(l) = ledgers.get_mut(&mk) {
                                l.trades_seen += 1;
                            }
                            if !is_live {
                                let fee_bps = specs
                                    .read()
                                    .get(&(meta.maker_venue, meta.symbol.clone()))
                                    .map(|s| s.maker_fee_bps)
                                    .unwrap_or(1.5);
                                let fill_opt = shadow_orders.get_mut(&mk).and_then(|so| {
                                    so.on_live_trade(
                                        side,
                                        price,
                                        qty,
                                        ts_ms,
                                        now,
                                        cfg.shadow.order_latency_ms,
                                        fee_bps,
                                    )
                                });
                                if let Some(sf) = fill_opt {
                                    let tcfg = track_cfg(&cfg, meta.track);
                                    if let Some(sig) = signals.get_mut(&mk) {
                                        sig.record_fill_cooldown(sf.side, now, tcfg.post_fill_cooldown_ms);
                                    }
                                    if let Some(l) = ledgers.get_mut(&mk) {
                                        let (rpnl, fee_usd, hold_s) = l.apply_fill(
                                            sf.side, sf.price, sf.qty, sf.fee_bps, sf.is_taker, now,
                                        );
                                        markouts.push(mk.clone(), sf.side, sf.price, now);
                                        let _ = append_jsonl(
                                            &fills_path,
                                            &FillLogRecord {
                                                ts_ms: now,
                                                mode: mode_str,
                                                track: meta.track.as_str(),
                                                symbol: &meta.symbol,
                                                venue: meta.maker_venue.as_str(),
                                                side: if sf.side == Side::Buy { "BUY" } else { "SELL" },
                                                price: sf.price,
                                                qty: sf.qty,
                                                notional_usd: sf.price * sf.qty,
                                                fee_bps: sf.fee_bps,
                                                fee_usd,
                                                is_taker: sf.is_taker,
                                                trigger: sf.trigger,
                                                rpnl_usd: rpnl,
                                                hold_sec: hold_s,
                                                pos_after: l.qty,
                                            },
                                        );
                                    }
                                    evaluate_symbol(
                                        &mk, now, is_live, mode_str, &cfg, &meta, &books, &specs,
                                        &io_adapter, &hl_main_adapter, &xyz_adapter,
                                        &mut ledgers, &mut signals, &mut shadow_orders,
                                        &mut live_orders, &mut markouts, &quota, daily_halted, &fills_path,
                                    ).await;
                                }
                            }
                        }
                    }
                    MarketEvent::StreamDown(v) => warn!("[hl-mm] stream down on {}", v),
                    MarketEvent::StreamUp(v) => info!("[hl-mm] stream up on {}", v),
                    MarketEvent::Funding(_) => {}
                }
            }
            Some(pev) = private_rx.recv() => {
                if !is_live {
                    continue;
                }
                let now = now_ms();
                match pev {
                    PrivateEvent::Fill(f) => {
                        let mk = sym_key(f.venue, &f.symbol);
                        if let Some(meta) = symbol_metas.get(&mk).cloned() {
                            let tcfg = track_cfg(&cfg, meta.track);
                            if let Some(sig) = signals.get_mut(&mk) {
                                sig.record_fill_cooldown(f.side, now, tcfg.post_fill_cooldown_ms);
                            }
                            let fill_qty = f.qty_delta.abs();
                            let fee_bps = if f.price * fill_qty > 0.0 {
                                (f.fee_usd / (f.price * fill_qty)) * 1e4
                            } else {
                                0.0
                            };
                            if let Some(l) = ledgers.get_mut(&mk) {
                                let (rpnl, fee_usd, hold_s) = l.apply_fill(
                                    f.side, f.price, fill_qty, fee_bps, !f.is_maker, now,
                                );
                                markouts.push(mk.clone(), f.side, f.price, now);
                                let _ = append_jsonl(
                                    &fills_path,
                                    &FillLogRecord {
                                        ts_ms: now,
                                        mode: mode_str,
                                        track: meta.track.as_str(),
                                        symbol: &meta.symbol,
                                        venue: meta.maker_venue.as_str(),
                                        side: if f.side == Side::Buy { "BUY" } else { "SELL" },
                                        price: f.price,
                                        qty: fill_qty,
                                        notional_usd: f.price * fill_qty,
                                        fee_bps,
                                        fee_usd,
                                        is_taker: !f.is_maker,
                                        trigger: if f.is_maker { "live_maker" } else { "live_taker" },
                                        rpnl_usd: rpnl,
                                        hold_sec: hold_s,
                                        pos_after: l.qty,
                                    },
                                );
                            }
                            if let Some(lo) = live_orders.get_mut(&mk) {
                                if f.side == Side::Buy { lo.bid = None; } else { lo.ask = None; }
                            }
                            evaluate_symbol(
                                &mk, now, is_live, mode_str, &cfg, &meta, &books, &specs,
                                &io_adapter, &hl_main_adapter, &xyz_adapter,
                                &mut ledgers, &mut signals, &mut shadow_orders,
                                &mut live_orders, &mut markouts, &quota, daily_halted, &fills_path,
                            ).await;
                        }
                    }
                    PrivateEvent::OrderUpdate(ou) => {
                        let mk = sym_key(ou.venue, &ou.symbol);
                        if matches!(ou.status, OrderStatus::Filled | OrderStatus::Canceled | OrderStatus::Rejected) {
                            if let Some(lo) = live_orders.get_mut(&mk) {
                                if lo.bid.as_ref().map(|o| o.cloid == ou.client_order_id || o.order_id == ou.order_id).unwrap_or(false) {
                                    lo.bid = None;
                                }
                                if lo.ask.as_ref().map(|o| o.cloid == ou.client_order_id || o.order_id == ou.order_id).unwrap_or(false) {
                                    lo.ask = None;
                                }
                            }
                        }
                    }
                    PrivateEvent::StreamReady(v) => info!("[hl-mm] private stream ready on {}", v),
                    PrivateEvent::StreamDown(v) => warn!("[hl-mm] private stream down on {}", v),
                }
            }
            _ = watchdog_iv.tick() => {
                let now = now_ms();
                let completed = markouts.poll(now, |k| ledgers.get(k).map(|l| l.last_maker_mid));
                for (k, horizon, bps) in completed {
                    if let Some(l) = ledgers.get_mut(&k) {
                        match horizon {
                            5 => { l.markout.sum_5s_bps += bps; l.markout.cnt_5s += 1; }
                            15 => {
                                l.markout.sum_15s_bps += bps;
                                l.markout.cnt_15s += 1;
                                if let Some(sig) = signals.get_mut(&k) {
                                    sig.record_markout_15s(bps);
                                }
                            }
                            60 => { l.markout.sum_60s_bps += bps; l.markout.cnt_60s += 1; }
                            _ => {}
                        }
                    }
                }
                let total_net: f64 = ledgers.values().map(|l| l.net_pnl_usd()).sum();
                if total_net > peak_net_pnl_usd {
                    peak_net_pnl_usd = total_net;
                }
                let dd = peak_net_pnl_usd - total_net;
                if dd > max_drawdown_usd {
                    max_drawdown_usd = dd;
                }
                let today = cst_day_key(now);
                if today != cur_day {
                    cur_day = today;
                    day_start_net_pnl_usd = total_net;
                    daily_halted = false;
                    halt_reason = None;
                }
                let daily_pnl = total_net - day_start_net_pnl_usd;
                if !daily_halted && daily_pnl <= -cfg.risk.max_daily_loss_usd {
                    daily_halted = true;
                    halt_reason = Some(format!(
                        "Daily loss ${:.2} exceeded breaker -${:.2}",
                        daily_pnl, cfg.risk.max_daily_loss_usd
                    ));
                    error!("[hl-mm] DAILY BREAKER TRIGGERED: {}", halt_reason.as_deref().unwrap_or(""));
                }
                let open_keys: Vec<String> = ledgers
                    .iter()
                    .filter(|(_, l)| l.qty.abs() > 1e-12)
                    .map(|(k, _)| k.clone())
                    .collect();
                for k in open_keys {
                    if let Some(meta) = symbol_metas.get(&k).cloned() {
                        evaluate_symbol(
                            &k, now, is_live, mode_str, &cfg, &meta, &books, &specs,
                            &io_adapter, &hl_main_adapter, &xyz_adapter,
                            &mut ledgers, &mut signals, &mut shadow_orders,
                            &mut live_orders, &mut markouts, &quota, daily_halted, &fills_path,
                        ).await;
                    }
                }
            }
            _ = quota_iv.tick() => {
                if is_live {
                    let probe = io_adapter.as_ref().or(hl_main_adapter.as_ref()).or(xyz_adapter.as_ref());
                    if let Some(adp) = probe {
                        if let Ok((used, cap, cum_vlm)) = adp.fetch_user_rate_limit().await {
                            quota.live_polled = true;
                            quota.hl_used = used;
                            quota.hl_cap = cap;
                            quota.hl_cum_vlm_usd = cum_vlm;
                            let ratio = if cap > 0 { used as f64 / cap as f64 } else { 0.0 };
                            quota.throttled = ratio >= cfg.quota.soft_usage_pct;
                            quota.paused_entries = cap > 0 && used + cfg.quota.hard_reserve_requests >= cap;
                        }
                    }
                }
            }
            _ = flush_iv.tick() => {
                let now = now_ms();
                let total_net: f64 = ledgers.values().map(|l| l.net_pnl_usd()).sum();
                let daily_pnl = total_net - day_start_net_pnl_usd;
                let snap = build_snapshot(now, &ledgers, &quota, daily_pnl, max_drawdown_usd, daily_halted, &halt_reason);
                if let Err(e) = write_json_atomic(&state_path, &snap) {
                    warn!("[hl-mm] failed writing {}: {}", state_path.display(), e);
                }
            }
            _ = equity_iv.tick() => {
                let now = now_ms();
                let total_net: f64 = ledgers.values().map(|l| l.net_pnl_usd()).sum();
                let daily_pnl = total_net - day_start_net_pnl_usd;
                let total_vol: f64 = ledgers.values().map(|l| l.volume_usd).sum();
                let total_fills: u64 = ledgers.values().map(|l| l.fill_count).sum();
                let total_gross: f64 = ledgers.values().map(|l| (l.qty * l.last_maker_mid).abs()).sum();
                let io_pnl: f64 = ledgers.values().filter(|l| l.track == TrackKind::IoMaker).map(|l| l.net_pnl_usd()).sum();
                let alt_pnl: f64 = ledgers.values().filter(|l| l.track == TrackKind::AltSpike).map(|l| l.net_pnl_usd()).sum();
                let xyz_pnl: f64 = ledgers.values().filter(|l| l.track == TrackKind::XyzSpike).map(|l| l.net_pnl_usd()).sum();
                let _ = append_jsonl(
                    &equity_path,
                    &EquityLogRecord {
                        ts_ms: now,
                        mode: mode_str,
                        equity_usd: start_capital + total_net,
                        net_pnl_usd: total_net,
                        daily_pnl_usd: daily_pnl,
                        volume_usd: total_vol,
                        fills: total_fills,
                        gross_notional_usd: total_gross,
                        max_dd_usd: max_drawdown_usd,
                        io_pnl_usd: io_pnl,
                        alt_pnl_usd: alt_pnl,
                        xyz_pnl_usd: xyz_pnl,
                    },
                );
            }
            _ = status_iv.tick() => {
                let now = now_ms();
                let total_net: f64 = ledgers.values().map(|l| l.net_pnl_usd()).sum();
                let daily_pnl = total_net - day_start_net_pnl_usd;
                let snap = build_snapshot(now, &ledgers, &quota, daily_pnl, max_drawdown_usd, daily_halted, &halt_reason);
                info!(
                    "[MM-v2] mode={} fills={} (maker={}) vol=${:.0} net=${:+.3} (rpnl=${:+.3} upnl=${:+.3} fee=${:.3}) dd=${:.2} gross=${:.0} mk5={:+.2}bp mk15={:+.2}bp p50={:.1}s req/$v={:.2} toxic={}",
                    snap.mode,
                    snap.total_fills,
                    snap.total_maker_fills,
                    snap.total_volume_usd,
                    snap.total_net_pnl_usd,
                    snap.total_realized_pnl_usd,
                    snap.total_unrealized_pnl_usd,
                    snap.total_fees_usd,
                    snap.max_drawdown_usd,
                    snap.total_gross_notional_usd,
                    snap.overall_markout_5s_bps,
                    snap.overall_markout_15s_bps,
                    snap.hold_p50_sec,
                    snap.quota.session_reqs_per_dollar_vol,
                    snap.total_toxic_pulls,
                );
            }
        }
    }

    let _ = shutdown_tx.send(true);
    if is_live {
        if let Some(io) = &io_adapter { let _ = io.cancel_all(None).await; }
        if let Some(hlm) = &hl_main_adapter { let _ = hlm.cancel_all(None).await; }
        if let Some(xyz) = &xyz_adapter { if cfg.track_xyz.enabled { let _ = xyz.cancel_all(None).await; } }
    }
    Ok(())
}
