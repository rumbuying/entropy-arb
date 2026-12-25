use anyhow::{anyhow, Context, Result};
use arb_core::{now_us, BotConfig, Side, VenueId};
use arb_engine::{
    discover_carry_candidates, load_persisted_active_positions,
    pin_active_positions_into_candidates, ArbEngine,
};
use arb_telemetry::Telemetry;
use arb_venues::{
    ArcusAdapter, ArcusSigner, BackpackAdapter, BackpackSigner, BinanceFuturesLeader, BulkAdapter,
    BulkSigner, ExchangeAdapter, HlSigner, HyperliquidAdapter, LighterFfiSigner, LighterRhAdapter,
    MakerOrderReq, MarketEvent, ModifyOrderReq, NonceParity, OndoAdapter, OndoSigner,
    PopDexAdapter, PopDexSigner, PrivateEvent, SharedBooks, SharedSpecs, TakerOrderReq,
    POPDEX_MAINNET_CHAIN_ID,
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

    /// Optional path(s) to .env file(s) containing credentials (repeatable)
    #[arg(long, default_values_t = vec!["../.env".to_string()])]
    env_file: Vec<String>,

    /// Shadow mode: connect live feeds, run full pricing/risk/Lead-Lag, emit ZERO real orders
    #[arg(long)]
    shadow: bool,

    /// Live smoke probe: run prudent minimal-notional ALO/modify/cancel + Lighter 0-fee roundtrip check
    #[arg(long)]
    probe: bool,

    /// Live Maker-Taker trading mode
    #[arg(long)]
    live: bool,

    /// Cleanly flatten all open positions across Arcus / Entropy / HL-Main / Lighter-RH / PopDEX (respecting ignored_symbols)
    #[arg(long)]
    flatten_legacy: bool,

    /// Generate a fresh local secp256k1 Agent Keypair for PopDEX (offline, zero network calls)
    #[arg(long)]
    popdex_keygen: bool,

    /// Authorize a PopDEX Agent Key on-chain using ephemeral POPDEX_MAIN_PRIVATE_KEY env var (EIP-712 0x7f)
    #[arg(long)]
    popdex_approve_agent: bool,

    /// Agent address to authorize (used with --popdex-approve-agent; defaults to derived POPDEX_AGENT_PRIVATE_KEY address)
    #[arg(long)]
    agent_address: Option<String>,

    /// Agent name on PopDEX (max 32 ASCII bytes, unique per main account)
    #[arg(long, default_value = "EntropyBot")]
    agent_name: String,

    /// Run a safe PopDEX live smoke test (account check + far-from-mid PostOnly place/cancel; zero fill risk)
    #[arg(long)]
    popdex_smoke: bool,

    /// Optional auto-stop duration in seconds (for timed shadow or Stage-B validation runs)
    #[arg(long)]
    duration_sec: Option<u64>,
}

fn load_env_files(paths: &[String]) {
    let mut loaded_any = false;
    for p in paths {
        let path = Path::new(p);
        if path.exists() {
            let _ = dotenvy::from_path(path);
            loaded_any = true;
        }
    }
    if !loaded_any {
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
    load_env_files(&cli.env_file);

    if cli.popdex_keygen {
        let (pk, addr) = PopDexSigner::generate_fresh_keypair()?;
        println!("=== Fresh PopDEX Agent Keypair (generated locally via /dev/urandom) ===");
        println!("Agent Address : {addr}");
        println!("Agent PrivKey : {pk}");
        println!();
        println!("Next steps (AFTER depositing USDT into your PopDEX main wallet):");
        println!("  1) Add to /root/code/entropy/.env :");
        println!("     POPDEX_MAIN_ADDRESS=<YOUR_MAIN_EVM_ADDRESS>");
        println!("     POPDEX_AGENT_PRIVATE_KEY={pk}");
        println!("  2) Authorize this Agent Key once (main key is NEVER stored on disk):");
        println!("     POPDEX_MAIN_PRIVATE_KEY=0x<MAIN_PK> ./target/release/arb-bot --popdex-approve-agent");
        return Ok(());
    }

    if cli.popdex_approve_agent {
        return run_popdex_approve_agent(cli.agent_address.as_deref(), &cli.agent_name).await;
    }

    if cli.popdex_smoke {
        return run_popdex_smoke(&cli.config).await;
    }

    let mode_count =
        (cli.shadow as u8) + (cli.probe as u8) + (cli.live as u8) + (cli.flatten_legacy as u8);
    if mode_count != 1 {
        return Err(anyhow!(
            "specify exactly one mode: --shadow, --probe, --live, --flatten-legacy, --popdex-keygen, --popdex-approve-agent, or --popdex-smoke"
        ));
    }

    let cfg_txt = std::fs::read_to_string(&cli.config)
        .with_context(|| format!("read config {:?}", cli.config))?;
    let mut cfg: BotConfig = toml::from_str(&cfg_txt)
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

    let lighter_main_signer = if std::env::var("LIGHTER_API_PRIVATE_KEY").is_ok() {
        match (
            env_req("LIGHTER_ACCOUNT_INDEX"),
            env_req("LIGHTER_API_KEY_INDEX"),
            env_req("LIGHTER_API_PRIVATE_KEY"),
        ) {
            (Ok(acc_s), Ok(key_s), Ok(pk)) => {
                let acc: i64 = acc_s.parse()?;
                let kidx: i32 = key_s.parse()?;
                let so_path = PathBuf::from(&cfg.general.lighter_signer_so);
                Some(Arc::new(LighterFfiSigner::spawn(
                    &so_path,
                    arb_venues::lighter::LIGHTER_MAIN_REST_URL,
                    &pk,
                    arb_venues::lighter::LIGHTER_MAIN_CHAIN_ID,
                    kidx,
                    acc,
                    true,
                )?))
            }
            _ => None,
        }
    } else {
        None
    };

    let popdex_signer = match (
        env_req("POPDEX_MAIN_ADDRESS"),
        env_req("ARB_POPDEX_AGENT_PRIVATE_KEY").or_else(|_| env_req("POPDEX_AGENT_PRIVATE_KEY")),
    ) {
        (Ok(main_addr), Ok(agent_pk)) => {
            let chain_id = std::env::var("POPDEX_CHAIN_ID")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(POPDEX_MAINNET_CHAIN_ID);
            let s = PopDexSigner::from_hex(&agent_pk, Some(&main_addr), chain_id, NonceParity::Even)?;
            info!(
                "[boot] PopDEX signer ready (main={} agent={} chain_id={} parity=Even)",
                s.main_address_hex(),
                s.signer_address_hex(),
                s.chain_id
            );
            Some(Arc::new(s))
        }
        _ => None,
    };

    let bulk_owner = env_req("BULK_OWNER")
        .or_else(|_| env_req("GRID_BULK_OWNER"))
        .ok();
    let bulk_signer = match env_req("BULK_SECRET").or_else(|_| env_req("GRID_BULK_SECRET")) {
        Ok(sec) => match BulkSigner::from_base58(&sec, true) {
            Ok(s) => {
                info!("[boot] Bulk signer ready (pubkey={})", s.pubkey_b58);
                Some(Arc::new(s))
            }
            Err(e) => {
                warn!("[boot] Bulk secret invalid, disabling Bulk: {e}");
                None
            }
        },
        Err(_) => None,
    };

    let backpack_signer = match (env_req("BACKPACK_API_KEY"), env_req("BACKPACK_API_SECRET")) {
        (Ok(key), Ok(sec)) => match BackpackSigner::from_base64(&key, &sec) {
            Ok(s) => {
                info!(
                    "[boot] Backpack signer ready (key={}...)",
                    &s.api_key_b64.chars().take(8).collect::<String>()
                );
                Some(Arc::new(s))
            }
            Err(e) => {
                warn!("[boot] Backpack credentials invalid, disabling Backpack: {e}");
                None
            }
        },
        _ => None,
    };

    let ondo_signer = match (
        env_req("ONDO_API_KEY").or_else(|_| env_req("GRID_ONDO_API_KEY")),
        env_req("ONDO_API_SECRET").or_else(|_| env_req("GRID_ONDO_API_SECRET")),
    ) {
        (Ok(key), Ok(sec)) => match OndoSigner::new(&key, &sec) {
            Ok(s) => {
                info!(
                    "[boot] Ondo signer ready (key={}...)",
                    &s.api_key.chars().take(8).collect::<String>()
                );
                Some(Arc::new(s))
            }
            Err(e) => {
                warn!("[boot] Ondo credentials invalid, disabling Ondo: {e}");
                None
            }
        },
        _ => None,
    };

    // Partition symbols by venue role (Mode B Maker-Taker + Mode A Funding Carry)
    let mut arc_syms: Vec<(String, Option<String>)> = Vec::new();
    let mut lrh_syms: Vec<(String, Option<String>)> = Vec::new();
    let mut lmn_syms: Vec<(String, Option<String>)> = Vec::new();
    let mut ent_syms: Vec<(String, Option<String>)> = Vec::new();
    let mut hl_main_syms: Vec<(String, Option<String>)> = Vec::new();
    let mut hl_xyz_syms: Vec<(String, Option<String>)> = Vec::new();
    let mut bf_leader_syms: Vec<(String, Option<String>)> = Vec::new();
    let mut popdex_syms: Vec<(String, Option<String>)> = Vec::new();
    let mut bulk_syms: Vec<(String, Option<String>)> = Vec::new();
    let mut backpack_syms: Vec<(String, Option<String>)> = Vec::new();
    let mut ondo_syms: Vec<(String, Option<String>)> = Vec::new();
    let ignored: std::collections::HashSet<String> = cfg
        .general
        .ignored_symbols
        .iter()
        .map(|s| s.to_uppercase())
        .collect();
    let ignored_venues = cfg.general.ignored_venue_sets();
    let is_venue_ignored = |v: VenueId, sym: &str| -> bool {
        let su = sym.to_uppercase();
        ignored.contains(&su)
            || ignored_venues
                .get(&v)
                .map(|set| set.contains(&su))
                .unwrap_or(false)
    };
    let push_uniq = |list: &mut Vec<(String, Option<String>)>, sym: &str, ov: Option<String>| {
        if !list.iter().any(|(s, _)| s == sym) {
            list.push((sym.to_string(), ov));
        }
    };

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
        let uses_pd = sc.maker_venues.contains(&VenueId::PopDex)
            || sc.primary_hedge == VenueId::PopDex
            || sc.fallback_hedge == Some(VenueId::PopDex);

        if uses_arc {
            push_uniq(&mut arc_syms, &sc.symbol, sc.arcus_symbol.clone());
        }
        if uses_lrh {
            push_uniq(&mut lrh_syms, &sc.symbol, sc.lighter_symbol.clone());
        }
        if uses_ent {
            push_uniq(&mut ent_syms, &sc.symbol, sc.entropy_symbol.clone());
        }
        if uses_hlm {
            push_uniq(&mut hl_main_syms, &sc.symbol, None);
        }
        if uses_bf {
            push_uniq(&mut bf_leader_syms, &sc.symbol, None);
        }
        if uses_pd {
            push_uniq(&mut popdex_syms, &sc.symbol, sc.popdex_symbol.clone());
        }
    }

    // Boot-time cross-venue market discovery for Mode A Carry (strictly excludes ignored_symbols & active Mode B)
    if cfg.carry.enabled && cfg.carry.auto_discover_candidates && !cli.probe && !cli.flatten_legacy {
        let mut disc_excluded = ignored.clone();
        for sc in &cfg.symbols {
            if sc.enabled && !sc.reduce_only {
                disc_excluded.insert(sc.symbol.to_uppercase());
            }
        }
        let discovered = discover_carry_candidates(
            &cfg.carry,
            &disc_excluded,
            &ignored_venues,
            popdex_signer.is_some() || cli.shadow,
            lighter_main_signer.is_some() || cli.shadow,
            bulk_signer.is_some() || cli.shadow,
            backpack_signer.is_some() || cli.shadow,
            ondo_signer.is_some() || cli.shadow,
        )
        .await;
        if !discovered.is_empty() {
            cfg.carry.candidates = discovered;
        }
    }
    // Always pin persisted active Carry positions into candidates so open positions can NEVER be
    // dropped on restart by discovery caps or temporary volume dips!
    if cfg.carry.enabled && !cli.probe && !cli.flatten_legacy {
        let persisted_pos = load_persisted_active_positions(&cfg.telemetry.log_dir);
        let pinned = pin_active_positions_into_candidates(&mut cfg.carry.candidates, &persisted_pos);
        if pinned > 0 {
            info!(
                "[CARRY-BOOT-PIN] pinned {} active position(s)/leg(s) from {}/carry_state.json into candidate list",
                pinned, cfg.telemetry.log_dir
            );
        }
    }

    let mut carry_uses_hl_main = false;
    if cfg.carry.enabled {
        for cc in &cfg.carry.candidates {
            if ignored.contains(&cc.symbol.to_uppercase()) {
                continue;
            }
            // Subscribe Binance Futures `bookTicker` leader feed for all Crypto Carry symbols
            // so Carry Maker ALO open/close orders get instant 50ms Toxic-Pull & Fast-Chase protection!
            if cc.asset_class != arb_core::AssetClass::UsEquity {
                push_uniq(&mut bf_leader_syms, &cc.symbol, None);
            }
            for &v in &cc.venues {
                if is_venue_ignored(v, &cc.symbol) {
                    continue;
                }
                match v {
                    VenueId::Arcus => push_uniq(&mut arc_syms, &cc.symbol, cc.arcus_symbol.clone()),
                    VenueId::LighterRh => push_uniq(&mut lrh_syms, &cc.symbol, cc.lighter_symbol.clone()),
                    VenueId::LighterMain => push_uniq(&mut lmn_syms, &cc.symbol, cc.lighter_main_symbol.clone()),
                    VenueId::EntropyIo => push_uniq(&mut ent_syms, &cc.symbol, cc.entropy_symbol.clone()),
                    VenueId::HlXyz => push_uniq(&mut hl_xyz_syms, &cc.symbol, cc.xyz_symbol.clone()),
                    VenueId::HlMain => {
                        carry_uses_hl_main = true;
                        push_uniq(&mut hl_main_syms, &cc.symbol, None);
                    }
                    VenueId::PopDex => push_uniq(&mut popdex_syms, &cc.symbol, cc.popdex_symbol.clone()),
                    VenueId::Bulk => push_uniq(&mut bulk_syms, &cc.symbol, cc.bulk_symbol.clone()),
                    VenueId::Backpack => push_uniq(&mut backpack_syms, &cc.symbol, cc.backpack_symbol.clone()),
                    VenueId::Ondo => push_uniq(&mut ondo_syms, &cc.symbol, cc.ondo_symbol.clone()),
                    VenueId::BinanceF => {}
                }
            }
        }
    }

    // Instantiate adapters (unify HL spot equity strictly once across EntropyIo + HlMain!)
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
    let lighter_main = Arc::new(LighterRhAdapter::new_with_endpoint(
        VenueId::LighterMain,
        arb_venues::lighter::LIGHTER_MAIN_REST_URL.into(),
        arb_venues::lighter::LIGHTER_MAIN_WS_URL.into(),
        lighter_main_signer,
        Arc::clone(&books),
        Arc::clone(&specs),
        cfg.risk.lighter_rpm_hard,
        cfg.risk.lighter_rpm_hedge_reserve,
    ));
    let has_entropy = !ent_syms.is_empty();
    let entropy = Arc::new(
        HyperliquidAdapter::new(
            VenueId::EntropyIo,
            "io".into(),
            hl_signer.clone(),
            Arc::clone(&books),
            Arc::clone(&specs),
        )
        .with_spot_in_equity(true),
    );
    let hl_main = Arc::new(
        HyperliquidAdapter::new(
            VenueId::HlMain,
            "".into(),
            if carry_uses_hl_main || cli.flatten_legacy {
                hl_signer.clone()
            } else {
                None
            },
            Arc::clone(&books),
            Arc::clone(&specs),
        )
        // If EntropyIo is also active on the same HL unified account, ONLY EntropyIo includes
        // (spot.total - spot.hold) in `equity_usd`, eliminating all double-counting!
        .with_spot_in_equity(!has_entropy && !cli.flatten_legacy),
    );
    let hl_xyz_active = !hl_xyz_syms.is_empty() && (hl_signer.is_some() || cli.shadow);
    let hl_xyz = Arc::new(
        HyperliquidAdapter::new(
            VenueId::HlXyz,
            "xyz".into(),
            hl_signer.clone(),
            Arc::clone(&books),
            Arc::clone(&specs),
        )
        // Shares the exact same HL unified USDC account with EntropyIo + HlMain (spot counted ONCE in EntropyIo!)
        .with_spot_in_equity(false),
    );
    let binance_f = Arc::new(BinanceFuturesLeader::new(
        Arc::clone(&books),
        Arc::clone(&specs),
    ));
    let popdex_active = !popdex_syms.is_empty() && (popdex_signer.is_some() || cli.shadow);
    let popdex = Arc::new(PopDexAdapter::new(
        popdex_signer,
        Arc::clone(&books),
        Arc::clone(&specs),
    )?);
    let bulk_active = !bulk_syms.is_empty() && (bulk_signer.is_some() || cli.shadow);
    let bulk = Arc::new(BulkAdapter::new(
        bulk_owner,
        bulk_signer,
        Arc::clone(&books),
        Arc::clone(&specs),
        market_tx.clone(),
        private_tx.clone(),
    )?);
    let backpack_active = !backpack_syms.is_empty() && (backpack_signer.is_some() || cli.shadow);
    let backpack = Arc::new(BackpackAdapter::new(
        backpack_signer,
        Arc::clone(&books),
        Arc::clone(&specs),
        market_tx.clone(),
        private_tx.clone(),
    )?);
    let ondo_active = !ondo_syms.is_empty() && (ondo_signer.is_some() || cli.shadow);
    let ondo = Arc::new(OndoAdapter::new(
        ondo_signer,
        Arc::clone(&books),
        Arc::clone(&specs),
        market_tx.clone(),
        private_tx.clone(),
    )?);

    // When --flatten-legacy is set, dynamically discover ALL open positions across venues (skipping ignored_symbols!)
    if cli.flatten_legacy {
        let (sa, sl, se, sh) = tokio::join!(
            arcus.fetch_account_snapshot(),
            lighter.fetch_account_snapshot(),
            entropy.fetch_account_snapshot(),
            hl_main.fetch_account_snapshot(),
        );
        if let Ok(s) = sa {
            for p in s.positions {
                if p.size.abs() > 1e-12 && !ignored.contains(&p.symbol.to_uppercase()) {
                    push_uniq(&mut arc_syms, &p.symbol, None);
                }
            }
        }
        if let Ok(s) = sl {
            for p in s.positions {
                if p.size.abs() > 1e-12 && !ignored.contains(&p.symbol.to_uppercase()) {
                    push_uniq(&mut lrh_syms, &p.symbol, None);
                }
            }
        }
        if let Ok(s) = se {
            for p in s.positions {
                if p.size.abs() > 1e-12 && !ignored.contains(&p.symbol.to_uppercase()) {
                    push_uniq(&mut ent_syms, &p.symbol, None);
                }
            }
        }
        if let Ok(s) = sh {
            for p in s.positions {
                if p.size.abs() > 1e-12 && !ignored.contains(&p.symbol.to_uppercase()) {
                    push_uniq(&mut hl_main_syms, &p.symbol, None);
                }
            }
        }
        if popdex.has_signer() {
            if let Ok(s) = popdex.fetch_account_snapshot().await {
                for p in s.positions {
                    if p.size.abs() > 1e-12 && !ignored.contains(&p.symbol.to_uppercase()) {
                        push_uniq(&mut popdex_syms, &p.symbol, None);
                    }
                }
            }
        }
    }

    // Load market metadata concurrently
    let popdex_load_list = if popdex_active || (cli.flatten_legacy && popdex.has_signer()) {
        popdex_syms.clone()
    } else {
        Vec::new()
    };
    let bulk_load_list = if bulk_active {
        bulk_syms.clone()
    } else {
        Vec::new()
    };
    let backpack_load_list = if backpack_active {
        backpack_syms.clone()
    } else {
        Vec::new()
    };
    let ondo_load_list = if ondo_active {
        ondo_syms.clone()
    } else {
        Vec::new()
    };
    let xyz_load_list = if hl_xyz_active {
        hl_xyz_syms.clone()
    } else {
        Vec::new()
    };
    let (r_arc, r_lrh, r_lmn, r_ent, r_hlm, r_xyz, r_bf, r_pd, r_blk, r_bp, r_on) = tokio::join!(
        arcus.load_markets(&arc_syms),
        lighter.load_markets(&lrh_syms),
        lighter_main.load_markets(&lmn_syms),
        entropy.load_markets(&ent_syms),
        hl_main.load_markets(&hl_main_syms),
        async {
            if xyz_load_list.is_empty() {
                Ok(Vec::new())
            } else {
                hl_xyz.load_markets(&xyz_load_list).await
            }
        },
        binance_f.load_markets(&bf_leader_syms),
        async {
            if popdex_load_list.is_empty() {
                Ok(0usize)
            } else {
                popdex.load_markets(&popdex_load_list).await
            }
        },
        async {
            if bulk_load_list.is_empty() {
                Ok(())
            } else {
                bulk.load_markets(&bulk_load_list).await
            }
        },
        async {
            if backpack_load_list.is_empty() {
                Ok(())
            } else {
                backpack.load_markets(&backpack_load_list).await
            }
        },
        async {
            if ondo_load_list.is_empty() {
                Ok(())
            } else {
                ondo.load_markets(&ondo_load_list).await
            }
        },
    );
    r_arc?;
    r_lrh?;
    r_lmn?;
    r_ent?;
    r_hlm?;
    if let Err(e) = r_xyz {
        warn!("[boot] Trade.xyz (hl-xyz) load_markets warning: {e}");
    }
    r_bf?;
    if let Err(e) = r_pd {
        warn!("[boot] PopDEX load_markets warning: {e}");
    }
    if let Err(e) = r_blk {
        warn!("[boot] Bulk load_markets warning: {e}");
    }
    if let Err(e) = r_bp {
        warn!("[boot] Backpack load_markets warning: {e}");
    }
    if let Err(e) = r_on {
        warn!("[boot] Ondo load_markets warning: {e}");
    }

    if need_signers {
        lighter.refresh_nonce().await?;
        if !lmn_syms.is_empty() && lighter_main.fetch_account_snapshot().await.is_ok() {
            lighter_main.refresh_nonce().await?;
        }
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
    if !lmn_syms.is_empty() {
        lighter_main.spawn_tasks(
            market_tx.clone(),
            ptx_opt.clone(),
            cfg.general.funding_poll_sec,
            shutdown_rx.clone(),
        );
    }
    if !ent_syms.is_empty() {
        entropy.spawn_ws(market_tx.clone(), ptx_opt.clone(), shutdown_rx.clone());
    }
    if !hl_main_syms.is_empty() {
        let hlm_ptx = if carry_uses_hl_main { ptx_opt.clone() } else { None };
        hl_main.spawn_ws(market_tx.clone(), hlm_ptx, shutdown_rx.clone());
    }
    if !xyz_load_list.is_empty() {
        hl_xyz.spawn_ws(market_tx.clone(), ptx_opt.clone(), shutdown_rx.clone());
    }
    if !bf_leader_syms.is_empty() {
        binance_f.spawn_ws(market_tx.clone(), shutdown_rx.clone());
    }
    if !popdex_load_list.is_empty() {
        popdex.start_streams(market_tx.clone(), private_tx.clone(), shutdown_rx.clone());
    }
    if !bulk_load_list.is_empty() {
        let bulk_canon_syms: Vec<String> = bulk_load_list.iter().map(|(s, _)| s.clone()).collect();
        bulk.spawn_streams(bulk_canon_syms, shutdown_rx.clone());
    }
    if !backpack_load_list.is_empty() {
        let bp_canon_syms: Vec<String> = backpack_load_list.iter().map(|(s, _)| s.clone()).collect();
        backpack.spawn_streams(bp_canon_syms, shutdown_rx.clone());
    }
    if !ondo_load_list.is_empty() {
        let ondo_canon_syms: Vec<String> = ondo_load_list.iter().map(|(s, _)| s.clone()).collect();
        ondo.spawn_streams(ondo_canon_syms, shutdown_rx.clone());
    }

    // Mode 1: Prudent minimal-size live smoke probe (--probe)
    if cli.probe {
        let res = run_live_probe(&books, &specs, &arcus, &entropy, &lighter).await;
        let _ = shutdown_tx.send(true);
        tokio::time::sleep(Duration::from_millis(300)).await;
        return res;
    }

    // Mode 1b: Clean legacy position flattener (--flatten-legacy)
    if cli.flatten_legacy {
        let res = run_flatten_legacy(&books, &specs, &arcus, &entropy, &hl_main, &lighter, &popdex, &ignored).await;
        let _ = shutdown_tx.send(true);
        tokio::time::sleep(Duration::from_millis(300)).await;
        return res;
    }

    // Mode 2 & 3: --shadow or --live
    let mut adapters: HashMap<VenueId, Arc<dyn ExchangeAdapter>> = HashMap::new();
    adapters.insert(VenueId::Arcus, arcus);
    adapters.insert(VenueId::LighterRh, lighter);
    if !lmn_syms.is_empty() {
        adapters.insert(VenueId::LighterMain, lighter_main);
    }
    if !ent_syms.is_empty() {
        adapters.insert(VenueId::EntropyIo, entropy);
    }
    if !hl_main_syms.is_empty() {
        adapters.insert(VenueId::HlMain, hl_main);
    }
    if hl_xyz_active {
        adapters.insert(VenueId::HlXyz, hl_xyz);
    }
    if !bf_leader_syms.is_empty() {
        adapters.insert(VenueId::BinanceF, binance_f);
    }
    if popdex_active {
        adapters.insert(VenueId::PopDex, popdex);
    }
    if bulk_active {
        adapters.insert(VenueId::Bulk, bulk);
    }
    if backpack_active {
        adapters.insert(VenueId::Backpack, backpack);
    }
    if ondo_active {
        adapters.insert(VenueId::Ondo, ondo);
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

/// Cleanly flatten all open positions across Arcus / Entropy / HL-Main / Lighter-RH
/// using reduce-only IOC orders while strictly respecting `ignored_symbols` (e.g. NEAR).
#[allow(clippy::too_many_arguments)]
async fn run_flatten_legacy(
    books: &SharedBooks,
    specs: &SharedSpecs,
    arcus: &Arc<ArcusAdapter>,
    entropy: &Arc<HyperliquidAdapter>,
    hl_main: &Arc<HyperliquidAdapter>,
    lighter: &Arc<LighterRhAdapter>,
    popdex: &Arc<PopDexAdapter>,
    ignored: &std::collections::HashSet<String>,
) -> Result<()> {
    info!("=== FLATTEN LEGACY POSITIONS (REDUCE-ONLY IOC, IGNORING {:?}) ===", ignored);
    tokio::time::sleep(Duration::from_secs(4)).await;

    let _ = arcus.cancel_all(None).await;

    let (sa, sl, se, sh) = tokio::join!(
        arcus.fetch_account_snapshot(),
        lighter.fetch_account_snapshot(),
        entropy.fetch_account_snapshot(),
        hl_main.fetch_account_snapshot(),
    );
    let sa = sa?;
    let sl = sl?;
    let se = se?;
    let sh = sh?;
    let sp = if popdex.has_signer() {
        popdex.fetch_account_snapshot().await.ok()
    } else {
        None
    };
    let eq_before = sa.equity_usd
        + sl.equity_usd
        + se.equity_usd
        + sh.equity_usd
        + sp.as_ref().map(|s| s.equity_usd).unwrap_or(0.0);
    info!(
        "[FLATTEN BEFORE] Arcus=${:.4} | Lighter-RH=${:.4} | Entropy/HL=${:.4} (HLMain=${:.4}) | PopDEX=${:.4} | SUM=${:.4}",
        sa.equity_usd,
        sl.equity_usd,
        se.equity_usd,
        sh.equity_usd,
        sp.as_ref().map(|s| s.equity_usd).unwrap_or(0.0),
        eq_before
    );

    // Collect per-symbol map of venue -> signed_size
    let mut by_sym: std::collections::BTreeMap<String, Vec<(VenueId, f64)>> =
        std::collections::BTreeMap::new();
    for (vid, snap) in [
        (VenueId::EntropyIo, &se),
        (VenueId::HlMain, &sh),
        (VenueId::Arcus, &sa),
        (VenueId::LighterRh, &sl),
    ] {
        for p in &snap.positions {
            if p.size.abs() <= 1e-12 || ignored.contains(&p.symbol.to_uppercase()) {
                continue;
            }
            by_sym.entry(p.symbol.clone()).or_default().push((vid, p.size));
        }
    }
    if let Some(ref s) = sp {
        for p in &s.positions {
            if p.size.abs() <= 1e-12 || ignored.contains(&p.symbol.to_uppercase()) {
                continue;
            }
            by_sym
                .entry(p.symbol.clone())
                .or_default()
                .push((VenueId::PopDex, p.size));
        }
    }

    let mut last_hl_us = 0i64;
    let mut last_arc_us = 0i64;

    for (sym, legs) in by_sym {
        info!("[FLATTEN] processing {} legs={:?}", sym, legs);
        for (vid, signed_sz) in legs {
            let Some(spec) = specs.read().get(&(vid, sym.clone())).cloned() else {
                warn!("[FLATTEN] missing spec for {} {} — skipping", vid, sym);
                continue;
            };
            let Some(bbo) = books
                .read()
                .get(&(vid, sym.clone()))
                .and_then(|b| b.bbo())
            else {
                warn!("[FLATTEN] missing book for {} {} — skipping", vid, sym);
                continue;
            };
            let qty = spec.floor_qty(signed_sz.abs());
            let ntl = qty * bbo.mid;
            // Skip tiny exchange-sub-minimum dust (< min_base or < $1.50 on Lighter/Arcus)
            if qty < spec.min_base || ntl < 1.5 {
                info!(
                    "[FLATTEN] skip sub-min dust {} {} qty={:.6} (${:.2})",
                    vid, sym, signed_sz, ntl
                );
                continue;
            }
            // Space HL & Arcus writes cleanly by 11s so 1-per-10s drip pools never reject!
            let now = now_us();
            if matches!(vid, VenueId::EntropyIo | VenueId::HlMain) && last_hl_us > 0 {
                let wait_ms = (11_000 - (now - last_hl_us) / 1000).max(0) as u64;
                if wait_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                }
            }
            if vid == VenueId::Arcus && last_arc_us > 0 {
                let wait_ms = (11_000 - (now - last_arc_us) / 1000).max(0) as u64;
                if wait_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                }
            }

            let side = if signed_sz > 0.0 { Side::Sell } else { Side::Buy };
            let slip = 0.008; // 80bp reduce-only IOC cap for deterministic weekend fill
            let limit_px = match side {
                Side::Buy => spec.round_price(bbo.ask_px * (1.0 + slip), true),
                Side::Sell => spec.round_price(bbo.bid_px * (1.0 - slip), false),
            };
            let cloid = match vid {
                VenueId::EntropyIo | VenueId::HlMain => format!("0x{:032x}", now_us() as u64),
                _ => format!("flat-{}", now_us()),
            };
            let req = TakerOrderReq {
                symbol: sym.clone(),
                side,
                qty,
                limit_px,
                reduce_only: true,
                client_order_id: cloid,
                is_hedge_priority: true,
            };
            let out = match vid {
                VenueId::Arcus => {
                    last_arc_us = now_us();
                    arcus.send_taker_ioc(req).await
                }
                VenueId::EntropyIo => {
                    last_hl_us = now_us();
                    entropy.send_taker_ioc(req).await
                }
                VenueId::HlMain => {
                    last_hl_us = now_us();
                    hl_main.send_taker_ioc(req).await
                }
                VenueId::LighterRh => lighter.send_taker_ioc(req).await,
                VenueId::PopDex => popdex.send_taker_ioc(req).await,
                VenueId::LighterMain
                | VenueId::Bulk
                | VenueId::Backpack
                | VenueId::Ondo
                | VenueId::HlXyz
                | VenueId::BinanceF => continue,
            };
            info!(
                "[FLATTEN-LEG] {} {} {} qty={:.6} (ntl=${:.2}) -> status={:?} filled={:.6} avg={:?} err={:?}",
                vid, sym, side, qty, ntl, out.status, out.filled_qty, out.avg_px, out.err
            );
        }
    }

    tokio::time::sleep(Duration::from_secs(3)).await;
    let (sa2, sl2, se2, sh2) = tokio::join!(
        arcus.fetch_account_snapshot(),
        lighter.fetch_account_snapshot(),
        entropy.fetch_account_snapshot(),
        hl_main.fetch_account_snapshot(),
    );
    let sa2 = sa2?;
    let sl2 = sl2?;
    let se2 = se2?;
    let sh2 = sh2?;
    let eq_after = sa2.equity_usd + sl2.equity_usd + se2.equity_usd + sh2.equity_usd;
    info!(
        "[FLATTEN AFTER ] Arcus=${:.4} | Lighter-RH=${:.4} | Entropy/HL=${:.4} (HLMain=${:.4}) | SUM=${:.4} (delta=${:+.4})",
        sa2.equity_usd, sl2.equity_usd, se2.equity_usd, sh2.equity_usd, eq_after, eq_after - eq_before
    );
    for (name, snap) in [
        ("Arcus", &sa2),
        ("Lighter-RH", &sl2),
        ("Entropy", &se2),
        ("HL-Main", &sh2),
    ] {
        let rem: Vec<String> = snap
            .positions
            .iter()
            .filter(|p| p.size.abs() > 1e-12 && !ignored.contains(&p.symbol.to_uppercase()))
            .map(|p| format!("{}:{:+.6}", p.symbol, p.size))
            .collect();
        info!("[FLATTEN REM   ] {} => {:?}", name, rem);
    }
    Ok(())
}

async fn run_popdex_approve_agent(agent_addr_opt: Option<&str>, agent_name: &str) -> Result<()> {
    let main_pk = env_req("POPDEX_MAIN_PRIVATE_KEY").map_err(|_| {
        anyhow!(
            "POPDEX_MAIN_PRIVATE_KEY must be provided ephemerally in env (NEVER save main wallet private key in .env!)"
        )
    })?;
    let chain_id = std::env::var("POPDEX_CHAIN_ID")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(POPDEX_MAINNET_CHAIN_ID);
    let agent_addr = if let Some(a) = agent_addr_opt {
        a.trim().to_string()
    } else if let Ok(agent_pk) =
        env_req("ARB_POPDEX_AGENT_PRIVATE_KEY").or_else(|_| env_req("POPDEX_AGENT_PRIVATE_KEY"))
    {
        let s = PopDexSigner::from_hex(&agent_pk, None, chain_id, NonceParity::Even)?;
        s.signer_address_hex()
    } else {
        return Err(anyhow!(
            "provide --agent-address 0x... OR set POPDEX_AGENT_PRIVATE_KEY in .env"
        ));
    };

    let tx = arb_venues::popdex::approve_agent_on_chain(&main_pk, &agent_addr, agent_name, chain_id)
        .await?;
    println!("PopDEX Agent authorization completed: {tx}");
    Ok(())
}

async fn run_popdex_smoke(_config_path: &Path) -> Result<()> {
    let main_addr = env_req("POPDEX_MAIN_ADDRESS")?;
    let agent_pk =
        env_req("ARB_POPDEX_AGENT_PRIVATE_KEY").or_else(|_| env_req("POPDEX_AGENT_PRIVATE_KEY"))?;
    let chain_id = std::env::var("POPDEX_CHAIN_ID")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(POPDEX_MAINNET_CHAIN_ID);
    let signer = Arc::new(PopDexSigner::from_hex(
        &agent_pk,
        Some(&main_addr),
        chain_id,
        NonceParity::Even,
    )?);
    let books: SharedBooks = Arc::new(RwLock::new(HashMap::new()));
    let specs: SharedSpecs = Arc::new(RwLock::new(HashMap::new()));
    let popdex = Arc::new(PopDexAdapter::new(
        Some(signer),
        Arc::clone(&books),
        Arc::clone(&specs),
    )?);

    let (mtx, _mrx) = mpsc::unbounded_channel();
    let (ptx, _prx) = mpsc::unbounded_channel();
    let (sd_tx, sd_rx) = watch::channel(false);

    let loaded = popdex
        .load_markets(&[("BTC".into(), None), ("STRK".into(), None)])
        .await?;
    info!("[popdex-smoke] loaded {} markets", loaded);
    let snap = popdex.fetch_account_snapshot().await?;
    info!(
        "[popdex-smoke] account equity=${:.2} free=${:.2} margin_used=${:.2} open_positions={}",
        snap.equity_usd,
        snap.free_collateral_usd,
        snap.margin_used_usd,
        snap.positions.len()
    );

    popdex.start_streams(mtx, ptx, sd_rx);
    tokio::time::sleep(Duration::from_secs(3)).await;

    let sym = "STRK";
    let bbo = books
        .read()
        .get(&(VenueId::PopDex, sym.to_string()))
        .and_then(|b| b.bbo())
        .ok_or_else(|| anyhow!("no live WS BBO received for PopDEX {sym}"))?;
    let spec = specs
        .read()
        .get(&(VenueId::PopDex, sym.to_string()))
        .cloned()
        .ok_or_else(|| anyhow!("missing PopDEX spec for {sym}"))?;
    info!(
        "[popdex-smoke] live WS {sym} BBO bid={:.6} ask={:.6} spread={:.2}bp",
        bbo.bid_px, bbo.ask_px, bbo.spread_bps
    );

    // Safe far-from-mid (-25% below bid) PostOnly order (~$12 notional, ZERO fill risk) -> immediate cancel
    let safe_px = spec.round_price(bbo.bid_px * 0.75, false);
    let qty = spec.floor_qty((12.0 / safe_px).max(spec.min_base));
    let cloid = format!("arb-smoke-{}", now_us() % 1_000_000_000);
    let out = popdex
        .place_maker_alo(MakerOrderReq {
            symbol: sym.into(),
            side: Side::Buy,
            price: safe_px,
            qty,
            reduce_only: false,
            client_order_id: cloid.clone(),
        })
        .await;
    info!(
        "[popdex-smoke] PostOnly place -> status={:?} oid={:?} rtt={:.1}ms err={:?}",
        out.status,
        out.order_id,
        out.rtt_us as f64 / 1000.0,
        out.err
    );
    if let Some(oid) = out.order_id.as_deref() {
        tokio::time::sleep(Duration::from_millis(300)).await;
        match popdex.cancel_order(sym, oid, &cloid).await {
            Ok(()) => info!("[popdex-smoke] cancel_order oid={oid} OK!"),
            Err(e) => warn!("[popdex-smoke] cancel_order oid={oid} err={e}"),
        }
    }
    let _ = sd_tx.send(true);
    Ok(())
}
