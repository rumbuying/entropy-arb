use anyhow::{anyhow, Context, Result};
use arb_core::{now_us, BotConfig, Side, VenueId};
use arb_engine::ArbEngine;
use arb_telemetry::Telemetry;
use arb_venues::{
    ArcusAdapter, ArcusSigner, BinanceFuturesLeader, ExchangeAdapter, HlSigner, HyperliquidAdapter,
    LighterFfiSigner, LighterRhAdapter, MakerOrderReq, MarketEvent, ModifyOrderReq, PrivateEvent,
    SharedBooks, SharedSpecs, TakerOrderReq,
};
use clap::Parser;
use parking_lot::RwLock;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

#[derive(Parser, Debug)]
#[command(name = "arb-bot", about = "Low-latency multi-perp Maker-Taker arbitrage engine (Arcus + Lighter-RH + Entropy/HL)")]
struct Cli {
    /// Path to TOML strategy configuration
    #[arg(short, long, default_value = "config/strategy.toml")]
    config: PathBuf,

    /// Optional path to .env file containing credentials
    #[arg(long, default_value = "../.env")]
    env_file: PathBuf,

    /// Shadow mode: connect live feeds, run full pricing/risk/Lead-Lag, emit ZERO real orders
    #[arg(long)]
    shadow: bool,

    /// Live smoke probe: run prudent minimal-notional ALO/modify/cancel + Lighter 0-fee roundtrip check
    #[arg(long)]
    probe: bool,

    /// Live Maker-Taker trading mode
    #[arg(long)]
    live: bool,

    /// Optional auto-stop duration in seconds (for timed shadow or Stage-B validation runs)
    #[arg(long)]
    duration_sec: Option<u64>,
}

fn load_env(path: &Path) {
    if path.exists() {
        let _ = dotenvy::from_path(path);
    } else {
        let _ = dotenvy::dotenv();
    }
}

fn init_logging() {
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "info,hyper=warn,reqwest=warn,rustls=warn".into());
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .init();
}

fn env_req(key: &str) -> Result<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("missing required env var {key}"))
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    init_logging();
    load_env(&cli.env_file);

    let mode_count = (cli.shadow as u8) + (cli.probe as u8) + (cli.live as u8);
    if mode_count != 1 {
        return Err(anyhow!(
            "specify exactly one mode: --shadow, --probe, or --live"
        ));
    }

    let cfg_txt = std::fs::read_to_string(&cli.config)
        .with_context(|| format!("read config {:?}", cli.config))?;
    let cfg: BotConfig = toml::from_str(&cfg_txt)
        .with_context(|| format!("parse TOML {:?}", cli.config))?;

    let books: SharedBooks = Arc::new(RwLock::new(HashMap::new()));
    let specs: SharedSpecs = Arc::new(RwLock::new(HashMap::new()));
    let (market_tx, market_rx) = mpsc::unbounded_channel::<MarketEvent>();
    let (private_tx, private_rx) = mpsc::unbounded_channel::<PrivateEvent>();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Initialize signers for live/probe (optional in shadow)
    let need_signers = !cli.shadow;
    let arcus_signer = if need_signers || std::env::var("ARCUS_ADDRESS").is_ok() {
        match (
            env_req("ARCUS_ADDRESS"),
            env_req("ARCUS_API_KEY"),
            env_req("ARCUS_SECRET_KEY"),
        ) {
            (Ok(addr), Ok(key), Ok(sec)) => {
                let idx = std::env::var("ARCUS_ACCOUNT_INDEX")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                Some(Arc::new(ArcusSigner::from_creds(&addr, &key, &sec, idx)?))
            }
            _ if need_signers => return Err(anyhow!("Arcus credentials missing in .env")),
            _ => None,
        }
    } else {
        None
    };

    let hl_signer = if need_signers || std::env::var("HL_PRIVATE_KEY").is_ok() {
        match env_req("HL_PRIVATE_KEY") {
            Ok(pk) => {
                let addr = std::env::var("HL_ACCOUNT_ADDRESS").ok();
                Some(Arc::new(HlSigner::from_hex(&pk, addr.as_deref(), true)?))
            }
            _ if need_signers => return Err(anyhow!("HL_PRIVATE_KEY missing in .env")),
            _ => None,
        }
    } else {
        None
    };

    let lighter_signer = if need_signers || std::env::var("LIGHTER_RH_API_PRIVATE_KEY").is_ok() {
        match (
            env_req("LIGHTER_RH_ACCOUNT_INDEX"),
            env_req("LIGHTER_RH_API_KEY_INDEX"),
            env_req("LIGHTER_RH_API_PRIVATE_KEY"),
        ) {
            (Ok(acc_s), Ok(key_s), Ok(pk)) => {
                let acc: i64 = acc_s.parse()?;
                let kidx: i32 = key_s.parse()?;
                let so_path = PathBuf::from(&cfg.general.lighter_signer_so);
                Some(Arc::new(LighterFfiSigner::spawn(
                    &so_path,
                    arb_venues::lighter::LIGHTER_RH_REST_URL,
                    &pk,
                    arb_venues::lighter::LIGHTER_RH_CHAIN_ID,
                    kidx,
                    acc,
                    true,
                )?))
            }
            _ if need_signers => return Err(anyhow!("LIGHTER_RH_* credentials missing in .env")),
            _ => None,
        }
    } else {
        None
    };

    // Instantiate adapters
    let arcus = Arc::new(ArcusAdapter::new(
        arcus_signer,
        Arc::clone(&books),
        Arc::clone(&specs),
    ));
    let lighter = Arc::new(LighterRhAdapter::new(
        lighter_signer,
        Arc::clone(&books),
        Arc::clone(&specs),
        cfg.risk.lighter_rpm_hard,
        cfg.risk.lighter_rpm_hedge_reserve,
    ));
    let entropy = Arc::new(HyperliquidAdapter::new(
        VenueId::EntropyIo,
        "io".into(),
        hl_signer.clone(),
        Arc::clone(&books),
        Arc::clone(&specs),
    ));
    let hl_main = Arc::new(HyperliquidAdapter::new(
        VenueId::HlMain,
        "".into(),
        None, // Read-only 5.8ms Leader signal feed!
        Arc::clone(&books),
        Arc::clone(&specs),
    ));
    let binance_f = Arc::new(BinanceFuturesLeader::new(
        Arc::clone(&books),
        Arc::clone(&specs),
    ));

    // Partition symbols by venue role
    let mut arc_syms = Vec::new();
    let mut lrh_syms = Vec::new();
    let mut ent_syms = Vec::new();
    let mut hl_leader_syms = Vec::new();
    let mut bf_leader_syms = Vec::new();
    let ignored: std::collections::HashSet<String> = cfg
        .general
        .ignored_symbols
        .iter()
        .map(|s| s.to_uppercase())
        .collect();

    for sc in &cfg.symbols {
        if !sc.enabled || ignored.contains(&sc.symbol.to_uppercase()) {
            continue;
        }
        let uses_arc = sc.maker_venues.contains(&VenueId::Arcus)
            || sc.primary_hedge == VenueId::Arcus
            || sc.fallback_hedge == Some(VenueId::Arcus);
        let uses_lrh = sc.maker_venues.contains(&VenueId::LighterRh)
            || sc.primary_hedge == VenueId::LighterRh
            || sc.fallback_hedge == Some(VenueId::LighterRh);
        let uses_ent = sc.maker_venues.contains(&VenueId::EntropyIo)
            || sc.primary_hedge == VenueId::EntropyIo
            || sc.fallback_hedge == Some(VenueId::EntropyIo);
        let uses_hlm = sc.leader_venue == Some(VenueId::HlMain);
        let uses_bf = sc.leader_venue == Some(VenueId::BinanceF);

        if uses_arc {
            arc_syms.push((sc.symbol.clone(), sc.arcus_symbol.clone()));
        }
        if uses_lrh {
            lrh_syms.push((sc.symbol.clone(), sc.lighter_symbol.clone()));
        }
        if uses_ent {
            ent_syms.push((sc.symbol.clone(), sc.entropy_symbol.clone()));
        }
        if uses_hlm {
            hl_leader_syms.push((sc.symbol.clone(), None));
        }
        if uses_bf {
            bf_leader_syms.push((sc.symbol.clone(), None));
        }
    }

    // Load market metadata concurrently
    let (r_arc, r_lrh, r_ent, r_hlm, r_bf) = tokio::join!(
        arcus.load_markets(&arc_syms),
        lighter.load_markets(&lrh_syms),
        entropy.load_markets(&ent_syms),
        hl_main.load_markets(&hl_leader_syms),
        binance_f.load_markets(&bf_leader_syms),
    );
    r_arc?;
    r_lrh?;
    r_ent?;
    r_hlm?;
    r_bf?;

    if need_signers {
        lighter.refresh_nonce().await?;
    }

    // Spawn WS streams & funding pollers
    let ptx_opt = if cli.shadow { None } else { Some(private_tx.clone()) };
    arcus.spawn_tasks(
        market_tx.clone(),
        ptx_opt.clone(),
        cfg.general.funding_poll_sec,
        shutdown_rx.clone(),
    );
    lighter.spawn_tasks(
        market_tx.clone(),
        ptx_opt.clone(),
        cfg.general.funding_poll_sec,
        shutdown_rx.clone(),
    );
    if !ent_syms.is_empty() {
        entropy.spawn_ws(market_tx.clone(), ptx_opt.clone(), shutdown_rx.clone());
    }
    if !hl_leader_syms.is_empty() {
        hl_main.spawn_ws(market_tx.clone(), None, shutdown_rx.clone());
    }
    if !bf_leader_syms.is_empty() {
        binance_f.spawn_ws(market_tx.clone(), shutdown_rx.clone());
    }

    // Mode 1: Prudent minimal-size live smoke probe (--probe)
    if cli.probe {
        let res = run_live_probe(&books, &specs, &arcus, &entropy, &lighter).await;
        let _ = shutdown_tx.send(true);
        tokio::time::sleep(Duration::from_millis(300)).await;
        return res;
    }

    // Mode 2 & 3: --shadow or --live
    let mut adapters: HashMap<VenueId, Arc<dyn ExchangeAdapter>> = HashMap::new();
    adapters.insert(VenueId::Arcus, arcus);
    adapters.insert(VenueId::LighterRh, lighter);
    if !ent_syms.is_empty() {
        adapters.insert(VenueId::EntropyIo, entropy);
    }
    if !hl_leader_syms.is_empty() {
        adapters.insert(VenueId::HlMain, hl_main);
    }
    if !bf_leader_syms.is_empty() {
        adapters.insert(VenueId::BinanceF, binance_f);
    }

    let telemetry = Telemetry::start(
        &cfg.telemetry.log_dir,
        &cfg.telemetry.metrics_bind,
        cfg.telemetry.telegram_enabled,
        shutdown_rx.clone(),
    );

    let engine = ArbEngine::new(
        cfg,
        cli.shadow,
        books,
        specs,
        adapters,
        telemetry,
    );

    // Wait briefly for initial WS snapshots & DMS arming
    info!("[boot] waiting 3s for initial WS book snapshots & private streams...");
    tokio::time::sleep(Duration::from_secs(3)).await;
    engine.preflight_sync().await?;

    // Signal handler (Ctrl+C / SIGTERM) + optional timed duration
    let sd_sig = shutdown_tx.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        warn!("[signal] SIGINT received — initiating graceful shutdown");
        let _ = sd_sig.send(true);
    });
    if let Some(secs) = cli.duration_sec {
        let sd_dur = shutdown_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(secs)).await;
            info!("[timer] configured duration {}s elapsed — shutting down cleanly", secs);
            let _ = sd_dur.send(true);
        });
    }

    engine.run(market_rx, private_rx, shutdown_rx).await;
    let _ = shutdown_tx.send(true);
    info!("[boot] arb-bot exited cleanly");
    Ok(())
}

/// Prudent minimal-notional live execution smoke test verifying all 3 venues end-to-end:
/// 1. Arcus: safe far-from-mid ALO -> 1-RTT modify -> cancel ($0 fill risk)
/// 2. Entropy (hl:io): WS post safe far-from-mid ALO -> batchModify -> cancel ($0 fill risk)
/// 3. Lighter-RH: minimal ~$12 0-fee BUY + immediate reduce-only SELL flatten (verifies FFI + WS sendtx + WS fill settle)
async fn run_live_probe(
    books: &SharedBooks,
    specs: &SharedSpecs,
    arcus: &Arc<ArcusAdapter>,
    entropy: &Arc<HyperliquidAdapter>,
    lighter: &Arc<LighterRhAdapter>,
) -> Result<()> {
    info!("=== PHASE 2 LIVE EXECUTION SMOKE PROBE (PRUDENT MINIMAL SIZE) ===");
    tokio::time::sleep(Duration::from_secs(4)).await;

    let snap_before_arc = arcus.fetch_account_snapshot().await?;
    let snap_before_lrh = lighter.fetch_account_snapshot().await?;
    let snap_before_ent = entropy.fetch_account_snapshot().await?;
    let eq_before = snap_before_arc.equity_usd + snap_before_lrh.equity_usd + snap_before_ent.equity_usd;
    info!(
        "[PROBE BEFORE] Arcus=${:.4} | Lighter-RH=${:.4} | Entropy=${:.4} | SUM=${:.4}",
        snap_before_arc.equity_usd, snap_before_lrh.equity_usd, snap_before_ent.equity_usd, eq_before
    );

    // 1. Arcus safe far ALO -> modify -> cancel on SUI
    let arc_sym = "SUI";
    let arc_ctx = {
        let b = books.read().get(&(VenueId::Arcus, arc_sym.into())).and_then(|x| x.bbo());
        let s = specs.read().get(&(VenueId::Arcus, arc_sym.into())).cloned();
        (b, s)
    };
    if let (Some(bbo), Some(spec)) = arc_ctx {
        let safe_px = spec.round_price(bbo.bid_px * 0.985, false); // 1.5% below bid -> guaranteed no fill
        let qty = spec.floor_qty((12.0 / safe_px).max(spec.min_base));
        let cloid = format!("probe-arc-{}", now_us());
        info!("[PROBE 1/3 ARCUS] placing safe ALO BUY {} {:.4} @ {:.4}", arc_sym, qty, safe_px);
        let p = arcus
            .place_maker_alo(MakerOrderReq {
                symbol: arc_sym.into(),
                side: Side::Buy,
                price: safe_px,
                qty,
                reduce_only: false,
                client_order_id: cloid.clone(),
            })
            .await;
        info!(
            "[PROBE 1/3 ARCUS] place -> status={:?} oid={:?} rtt={:.1}ms err={:?}",
            p.status, p.order_id, p.rtt_us as f64 / 1000.0, p.err
        );
        if let Some(oid) = p.order_id {
            tokio::time::sleep(Duration::from_millis(300)).await;
            let mod_px = spec.round_price(safe_px + spec.tick_size, false);
            let m = arcus
                .modify_maker(ModifyOrderReq {
                    symbol: arc_sym.into(),
                    order_id: oid.clone(),
                    old_client_order_id: cloid.clone(),
                    new_client_order_id: format!("probe-arc-m-{}", now_us()),
                    side: Side::Buy,
                    new_price: mod_px,
                    new_qty: qty,
                    reduce_only: false,
                })
                .await;
            info!(
                "[PROBE 1/3 ARCUS] modify -> status={:?} oid={:?} rtt={:.1}ms err={:?}",
                m.status, m.order_id, m.rtt_us as f64 / 1000.0, m.err
            );
            let cancel_oid = m.order_id.unwrap_or(oid);
            let c = arcus.cancel_order(arc_sym, &cancel_oid, &m.client_order_id).await;
            info!("[PROBE 1/3 ARCUS] cancel -> {:?}", c);
        }
        let _ = arcus.cancel_all(Some(arc_sym)).await;
    } else {
        warn!("[PROBE 1/3 ARCUS] book/spec missing for {}", arc_sym);
    }

    // 2. Entropy (hl:io) WS post safe far ALO -> batchModify -> cancel on MU (or SNDK)
    let ent_sym = {
        if books.read().get(&(VenueId::EntropyIo, "SNDK".into())).and_then(|b| b.bbo()).is_some() {
            "SNDK"
        } else {
            "MU"
        }
    };
    let ent_ctx = {
        let b = books.read().get(&(VenueId::EntropyIo, ent_sym.into())).and_then(|x| x.bbo());
        let s = specs.read().get(&(VenueId::EntropyIo, ent_sym.into())).cloned();
        (b, s)
    };
    if let (Some(bbo), Some(spec)) = ent_ctx {
        let safe_px = spec.round_price(bbo.bid_px * 0.985, false);
        let qty = spec.floor_qty((13.0 / safe_px).max(spec.min_base));
        let cloid = entropy.next_cloid();
        info!("[PROBE 2/3 ENTROPY] WS post ALO BUY {} {:.4} @ {:.4}", ent_sym, qty, safe_px);
        let p = entropy
            .place_maker_alo(MakerOrderReq {
                symbol: ent_sym.into(),
                side: Side::Buy,
                price: safe_px,
                qty,
                reduce_only: false,
                client_order_id: cloid.clone(),
            })
            .await;
        info!(
            "[PROBE 2/3 ENTROPY] place -> status={:?} oid={:?} rtt={:.1}ms err={:?}",
            p.status, p.order_id, p.rtt_us as f64 / 1000.0, p.err
        );
        if let Some(oid) = p.order_id {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let mod_px = spec.round_price(safe_px + spec.effective_tick(safe_px), false);
            let new_cloid = entropy.next_cloid();
            let m = entropy
                .modify_maker(ModifyOrderReq {
                    symbol: ent_sym.into(),
                    order_id: oid.clone(),
                    old_client_order_id: cloid,
                    new_client_order_id: new_cloid.clone(),
                    side: Side::Buy,
                    new_price: mod_px,
                    new_qty: qty,
                    reduce_only: false,
                })
                .await;
            info!(
                "[PROBE 2/3 ENTROPY] batchModify -> status={:?} oid={:?} rtt={:.1}ms err={:?}",
                m.status, m.order_id, m.rtt_us as f64 / 1000.0, m.err
            );
            let cancel_oid = m.order_id.unwrap_or(oid);
            let c = entropy.cancel_order(ent_sym, &cancel_oid, &m.client_order_id).await;
            info!("[PROBE 2/3 ENTROPY] cancel -> {:?}", c);
        }
        let _ = entropy.cancel_all(Some(ent_sym)).await;
    } else {
        warn!("[PROBE 2/3 ENTROPY] book/spec missing for {}", ent_sym);
    }

    // 3. Lighter-RH 0-fee minimal taker BUY + immediate SELL reduce_only flatten on HYPE (tightest 0.8bp spread!)
    let lrh_sym = "HYPE";
    let lrh_ctx = {
        let b = books.read().get(&(VenueId::LighterRh, lrh_sym.into())).and_then(|x| x.bbo());
        let s = specs.read().get(&(VenueId::LighterRh, lrh_sym.into())).cloned();
        (b, s)
    };
    if let (Some(bbo), Some(spec)) = lrh_ctx {
        let qty = spec.floor_qty((12.5 / bbo.ask_px).max(spec.min_base));
        let buy_lim = spec.round_price(bbo.ask_px * 1.003, true);
        info!("[PROBE 3/3 LIGHTER-RH] 0-fee BUY {} {:.4} @ <= {:.4}", lrh_sym, qty, buy_lim);
        let bres = lighter
            .send_taker_ioc(TakerOrderReq {
                symbol: lrh_sym.into(),
                side: Side::Buy,
                qty,
                limit_px: buy_lim,
                reduce_only: false,
                client_order_id: "probe-lrh-buy".into(),
                is_hedge_priority: true,
            })
            .await;
        info!(
            "[PROBE 3/3 LIGHTER-RH] BUY -> status={:?} filled={:.4} avg={:?} ack={:.1}ms settle={:.1}ms err={:?}",
            bres.status,
            bres.filled_qty,
            bres.avg_px,
            (bres.ack_ts_us - bres.send_ts_us) as f64 / 1000.0,
            (bres.fill_ts_us - bres.send_ts_us) as f64 / 1000.0,
            bres.err
        );
        if bres.filled_qty > 1e-12 {
            let bbo2 = books
                .read()
                .get(&(VenueId::LighterRh, lrh_sym.into()))
                .and_then(|b| b.bbo())
                .unwrap_or(bbo);
            let sell_lim = spec.round_price(bbo2.bid_px * 0.997, false);
            let sres = lighter
                .send_taker_ioc(TakerOrderReq {
                    symbol: lrh_sym.into(),
                    side: Side::Sell,
                    qty: bres.filled_qty,
                    limit_px: sell_lim,
                    reduce_only: true,
                    client_order_id: "probe-lrh-sell".into(),
                    is_hedge_priority: true,
                })
                .await;
            info!(
                "[PROBE 3/3 LIGHTER-RH] FLATTEN SELL -> status={:?} filled={:.4} avg={:?} ack={:.1}ms settle={:.1}ms err={:?}",
                sres.status,
                sres.filled_qty,
                sres.avg_px,
                (sres.ack_ts_us - sres.send_ts_us) as f64 / 1000.0,
                (sres.fill_ts_us - sres.send_ts_us) as f64 / 1000.0,
                sres.err
            );
        }
    } else {
        error!("[PROBE 3/3 LIGHTER-RH] book/spec missing for {}", lrh_sym);
    }

    tokio::time::sleep(Duration::from_secs(2)).await;
    let snap_after_arc = arcus.fetch_account_snapshot().await?;
    let snap_after_lrh = lighter.fetch_account_snapshot().await?;
    let snap_after_ent = entropy.fetch_account_snapshot().await?;
    let eq_after = snap_after_arc.equity_usd + snap_after_lrh.equity_usd + snap_after_ent.equity_usd;
    info!(
        "[PROBE AFTER ] Arcus=${:.4} | Lighter-RH=${:.4} | Entropy=${:.4} | SUM=${:.4} (delta=${:+.4})",
        snap_after_arc.equity_usd,
        snap_after_lrh.equity_usd,
        snap_after_ent.equity_usd,
        eq_after,
        eq_after - eq_before
    );
    Ok(())
}
