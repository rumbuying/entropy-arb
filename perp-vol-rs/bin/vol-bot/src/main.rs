use anyhow::{Context, Result};
use clap::Parser;
use parking_lot::RwLock;
use serde::Deserialize;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::watch;
use tracing::{info, warn};
use vol_core::{canonical_symbol, VenueId, VolTaskConfig};
use vol_engine::{GlobalRiskConfig, VolEngine};
use vol_store::VolStore;
use vol_venues::{
    ArcusVenue, BinanceFuturesLeader, BulkVenue, LighterVenue, PopDexVenue, SharedBbos,
    SharedSpecs, SimVenue, VolVenue,
};

#[derive(Parser, Debug)]
#[command(name = "vol-bot", about = "Entropy Rust Low-Wear Volume & OI Farming Engine")]
struct Args {
    /// Path to TOML configuration file
    #[arg(long, default_value = "config/vol.toml")]
    config: PathBuf,
    /// One or more .env files with API credentials (loaded in priority order; first wins)
    #[arg(long)]
    env_file: Vec<PathBuf>,
    /// Override SQLite database path
    #[arg(long)]
    db: Option<PathBuf>,
    /// Override HTTP bind address (default from config, e.g. 127.0.0.1:8795)
    #[arg(long)]
    bind: Option<String>,
    /// Enable LIVE order execution (defaults to safe read-only DRY-RUN without this flag)
    #[arg(long, default_value_t = false)]
    live: bool,
    /// Run 100% offline simulation mode (SimA 0bp <-> SimB 1.5bp)
    #[arg(long, default_value_t = false)]
    sim: bool,
}

#[derive(Debug, Deserialize)]
struct AppConfig {
    #[serde(default)]
    server: ServerCfg,
    #[serde(default)]
    venues: VenuesCfg,
    #[serde(default)]
    risk: RiskCfg,
    #[serde(default)]
    tasks: Vec<VolTaskConfig>,
}

#[derive(Debug, Deserialize)]
struct ServerCfg {
    #[serde(default = "default_bind")]
    bind: String,
    #[serde(default = "default_db")]
    db_path: String,
    #[serde(default = "default_lighter_so")]
    lighter_so_path: String,
    #[serde(default = "default_reconcile_secs")]
    reconcile_interval_secs: u64,
}

impl Default for ServerCfg {
    fn default() -> Self {
        Self {
            bind: default_bind(),
            db_path: default_db(),
            lighter_so_path: default_lighter_so(),
            reconcile_interval_secs: default_reconcile_secs(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct VenuesCfg {
    #[serde(default = "default_true")]
    mainnet: bool,
    #[serde(default = "default_true")]
    shared_api_mode: bool,
    /// When true (dedicated subaccount mode), ONLY read `VOL_*` credentials and NEVER fall back to
    /// `perp-arb-rs` / `perp-grid-rs` keys! Guarantees 100% wallet isolation.
    #[serde(default)]
    strict_vol_env_only: bool,
    #[serde(default = "default_true")]
    bulk: bool,
    #[serde(default = "default_true")]
    arcus: bool,
    #[serde(default = "default_true")]
    lighter: bool,
    #[serde(default)]
    lighter_rh: bool,
    #[serde(default = "default_true")]
    popdex: bool,
    #[serde(default = "default_true")]
    binance_leader: bool,
    #[serde(default = "default_bulk_w10s")]
    bulk_max_writes_per_10s: usize,
    #[serde(default = "default_arcus_r10s")]
    arcus_max_reqs_per_10s: usize,
    #[serde(default = "default_lighter_rpm")]
    lighter_max_rpm: usize,
    #[serde(default = "default_popdex_r10s")]
    popdex_max_reqs_per_10s: usize,
}

impl Default for VenuesCfg {
    fn default() -> Self {
        Self {
            mainnet: true,
            shared_api_mode: true,
            strict_vol_env_only: false,
            bulk: true,
            arcus: true,
            lighter: true,
            lighter_rh: false,
            popdex: true,
            binance_leader: true,
            bulk_max_writes_per_10s: default_bulk_w10s(),
            arcus_max_reqs_per_10s: default_arcus_r10s(),
            lighter_max_rpm: default_lighter_rpm(),
            popdex_max_reqs_per_10s: default_popdex_r10s(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RiskCfg {
    #[serde(default = "default_min_free")]
    min_free_margin_open_ratio: f64,
    #[serde(default = "default_emer_free")]
    emergency_free_margin_ratio: f64,
    #[serde(default = "default_global_burn")]
    max_global_daily_burn_usd: f64,
    /// Static exclusions formatted as "venue:SYMBOL", e.g. ["bulk:BTC", "bulk:HYPE", "arcus:NVDA"]
    #[serde(default)]
    excluded_venue_symbols: Vec<String>,
}

impl Default for RiskCfg {
    fn default() -> Self {
        Self {
            min_free_margin_open_ratio: default_min_free(),
            emergency_free_margin_ratio: default_emer_free(),
            max_global_daily_burn_usd: default_global_burn(),
            excluded_venue_symbols: vec![
                "bulk:BTC".into(),
                "bulk:HYPE".into(),
                "arcus:NVDA".into(),
                "arcus:AAPL".into(),
                "arcus:GOOGL".into(),
                "arcus:SNDK".into(),
                "arcus:MU".into(),
            ],
        }
    }
}

fn default_bind() -> String {
    "127.0.0.1:8795".into()
}
fn default_db() -> String {
    "data/perp-vol.sqlite3".into()
}
fn default_lighter_so() -> String {
    "vendor/lighter/lighter-signer-linux-amd64.so".into()
}
fn default_reconcile_secs() -> u64 {
    15
}
fn default_true() -> bool {
    true
}
fn default_bulk_w10s() -> usize {
    4
}
fn default_arcus_r10s() -> usize {
    8
}
fn default_lighter_rpm() -> usize {
    12
}
fn default_popdex_r10s() -> usize {
    12
}
fn default_min_free() -> f64 {
    0.30
}
fn default_emer_free() -> f64 {
    0.22
}
fn default_global_burn() -> f64 {
    35.0
}

fn env_first(keys: &[&str]) -> Option<String> {
    for k in keys {
        if let Ok(v) = std::env::var(k) {
            let t = v.trim().to_string();
            if !t.is_empty() {
                return Some(t);
            }
        }
    }
    None
}

fn parse_exclusions(raw: &[String]) -> Vec<(VenueId, String)> {
    let mut out = Vec::new();
    for item in raw {
        if let Some((v_str, sym)) = item.split_once(':') {
            if let Some(vid) = VenueId::from_str_loose(v_str) {
                out.push((vid, canonical_symbol(sym)));
            }
        }
    }
    out
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,vol_engine=info,vol_venues=info,vol_web=info".into()),
        )
        .init();

    let args = Args::parse();

    if !args.env_file.is_empty() {
        for env_path in &args.env_file {
            if env_path.exists() {
                dotenvy::from_path(env_path)
                    .with_context(|| format!("failed loading env file {}", env_path.display()))?;
                info!("[vol-bot] loaded env from {}", env_path.display());
            } else {
                warn!("[vol-bot] env file {} not found", env_path.display());
            }
        }
    } else if Path::new(".env").exists() {
        let _ = dotenvy::from_path(".env");
    }

    let cfg: AppConfig = if args.config.exists() {
        let raw = std::fs::read_to_string(&args.config)
            .with_context(|| format!("failed reading config {}", args.config.display()))?;
        toml::from_str(&raw)?
    } else {
        warn!(
            "[vol-bot] config {} not found; using safe defaults",
            args.config.display()
        );
        AppConfig {
            server: ServerCfg::default(),
            venues: VenuesCfg::default(),
            risk: RiskCfg::default(),
            tasks: Vec::new(),
        }
    };

    let bind_addr: SocketAddr = args
        .bind
        .unwrap_or_else(|| cfg.server.bind.clone())
        .parse()
        .context("invalid --bind address")?;

    let store = if args.sim {
        Arc::new(VolStore::open_in_memory()?)
    } else {
        let db_path = args
            .db
            .unwrap_or_else(|| PathBuf::from(&cfg.server.db_path));
        Arc::new(VolStore::open(&db_path)?)
    };

    // Seed any declarative tasks from TOML if not already present in SQLite (always start PAUSED on first seed!)
    let existing_ids: std::collections::HashSet<String> = store
        .load_tasks()?
        .into_iter()
        .map(|t| t.config.id)
        .collect();
    for mut t in cfg.tasks {
        t.symbols = t.canonical_symbols();
        if !existing_ids.contains(&t.id) && t.validate().is_ok() {
            let now = vol_core::now_ms();
            let _ = store.upsert_task(&vol_store::StoredTask {
                config: t,
                status: vol_core::TaskStatus::Paused,
                status_reason: Some("seeded_from_config_paused".into()),
                cycle_seq: 0,
                created_ts_ms: now,
                updated_ts_ms: now,
                wear_reset_ts_ms: 0,
                stop_flatten: false,
            });
        }
    }

    let specs: SharedSpecs = Arc::new(RwLock::new(HashMap::new()));
    let bbos: SharedBbos = Arc::new(RwLock::new(HashMap::new()));
    let mut venues: HashMap<VenueId, Arc<dyn VolVenue>> = HashMap::new();
    let mut binance_leader: Option<Arc<BinanceFuturesLeader>> = None;

    if args.sim {
        info!("[vol-bot] starting in 100% OFFLINE SIM mode (SimA 0bp <-> SimB 1.5bp)");
        let sim_a = Arc::new(SimVenue::new(
            VenueId::SimA,
            2000.0,
            0.0,
            3.5,
            specs.clone(),
            bbos.clone(),
        ));
        let sim_b = Arc::new(SimVenue::new(
            VenueId::SimB,
            2000.0,
            1.5,
            4.5,
            specs.clone(),
            bbos.clone(),
        ));
        // Demonstrate Shared-Account Guard in sim mode by injecting a foreign grid position on BTC
        sim_a.inject_foreign_position("BTC", 0.02);
        venues.insert(VenueId::SimA, sim_a);
        venues.insert(VenueId::SimB, sim_b);
    } else {
        let so_path = PathBuf::from(&cfg.server.lighter_so_path);
        let strict_env = cfg.venues.strict_vol_env_only;
        let pick_env = |vol_key: &str, fallbacks: &[&str]| -> Option<String> {
            if strict_env {
                env_first(&[vol_key])
            } else {
                let mut keys = Vec::with_capacity(1 + fallbacks.len());
                keys.push(vol_key);
                keys.extend_from_slice(fallbacks);
                env_first(&keys)
            }
        };
        if cfg.venues.bulk {
            let owner = pick_env("VOL_BULK_OWNER", &["GRID_BULK_OWNER", "BULK_OWNER"]);
            let secret = pick_env("VOL_BULK_SECRET", &["GRID_BULK_SECRET", "BULK_SECRET"]);
            match BulkVenue::new(
                cfg.venues.mainnet,
                owner,
                secret.as_deref(),
                cfg.venues.bulk_max_writes_per_10s,
                specs.clone(),
                bbos.clone(),
            ) {
                Ok(v) => {
                    info!(
                        "[vol-bot] Bulk venue ready (creds={}, cap={}/10s, strict_vol_env={})",
                        v.has_credentials(),
                        cfg.venues.bulk_max_writes_per_10s,
                        strict_env
                    );
                    venues.insert(VenueId::Bulk, Arc::new(v));
                }
                Err(e) => warn!("[vol-bot] Bulk init failed: {e}"),
            }
        }
        if cfg.venues.arcus {
            let addr = pick_env("VOL_ARCUS_ADDRESS", &["GRID_ARCUS_ADDRESS", "ARCUS_ADDRESS"]);
            let key = pick_env("VOL_ARCUS_API_KEY", &["GRID_ARCUS_API_KEY", "ARCUS_API_KEY"]);
            let sec = pick_env(
                "VOL_ARCUS_SECRET_KEY",
                &["GRID_ARCUS_SECRET_KEY", "ARCUS_SECRET_KEY"],
            );
            let aidx = pick_env(
                "VOL_ARCUS_ACCOUNT_INDEX",
                &["GRID_ARCUS_ACCOUNT_INDEX", "ARCUS_ACCOUNT_INDEX"],
            )
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
            match ArcusVenue::new(
                addr.as_deref(),
                key.as_deref(),
                sec.as_deref(),
                aidx,
                cfg.venues.arcus_max_reqs_per_10s,
                specs.clone(),
                bbos.clone(),
            ) {
                Ok(v) => {
                    info!(
                        "[vol-bot] Arcus venue ready (creds={}, cap={}/10s)",
                        v.has_credentials(),
                        cfg.venues.arcus_max_reqs_per_10s
                    );
                    venues.insert(VenueId::Arcus, Arc::new(v));
                }
                Err(e) => warn!("[vol-bot] Arcus init failed: {e}"),
            }
        }
        if cfg.venues.lighter {
            let acct = pick_env(
                "VOL_LIGHTER_ACCOUNT_INDEX",
                &["GRID_LIGHTER_ACCOUNT_INDEX", "LIGHTER_ACCOUNT_INDEX"],
            )
            .and_then(|s| s.parse::<i64>().ok());
            let kidx = pick_env(
                "VOL_LIGHTER_API_KEY_INDEX",
                &["GRID_LIGHTER_API_KEY_INDEX", "LIGHTER_API_KEY_INDEX"],
            )
            .and_then(|s| s.parse::<i32>().ok());
            let pk = pick_env(
                "VOL_LIGHTER_API_PRIVATE_KEY",
                &["GRID_LIGHTER_API_PRIVATE_KEY", "LIGHTER_API_PRIVATE_KEY"],
            );
            match LighterVenue::new(
                VenueId::Lighter,
                Some(&so_path),
                acct,
                kidx,
                pk.as_deref(),
                cfg.venues.shared_api_mode,
                cfg.venues.lighter_max_rpm,
                specs.clone(),
                bbos.clone(),
            ) {
                Ok(v) => {
                    info!(
                        "[vol-bot] Lighter-Main venue ready (creds={}, shared_key={}, cap={}/min)",
                        v.has_credentials(),
                        cfg.venues.shared_api_mode,
                        cfg.venues.lighter_max_rpm
                    );
                    venues.insert(VenueId::Lighter, Arc::new(v));
                }
                Err(e) => warn!("[vol-bot] Lighter-Main init failed: {e}"),
            }
        }
        if cfg.venues.lighter_rh {
            let acct = pick_env("VOL_LIGHTER_RH_ACCOUNT_INDEX", &["LIGHTER_RH_ACCOUNT_INDEX"])
                .and_then(|s| s.parse::<i64>().ok());
            let kidx = pick_env("VOL_LIGHTER_RH_API_KEY_INDEX", &["LIGHTER_RH_API_KEY_INDEX"])
                .and_then(|s| s.parse::<i32>().ok());
            let pk = pick_env(
                "VOL_LIGHTER_RH_API_PRIVATE_KEY",
                &["LIGHTER_RH_API_PRIVATE_KEY"],
            );
            match LighterVenue::new(
                VenueId::LighterRh,
                Some(&so_path),
                acct,
                kidx,
                pk.as_deref(),
                cfg.venues.shared_api_mode,
                cfg.venues.lighter_max_rpm,
                specs.clone(),
                bbos.clone(),
            ) {
                Ok(v) => {
                    info!("[vol-bot] Lighter-RH venue ready (creds={})", v.has_credentials());
                    venues.insert(VenueId::LighterRh, Arc::new(v));
                }
                Err(e) => warn!("[vol-bot] Lighter-RH init failed: {e}"),
            }
        }
        if cfg.venues.popdex {
            let main_addr = pick_env("VOL_POPDEX_MAIN_ADDRESS", &["POPDEX_MAIN_ADDRESS"]);
            let agent_pk = pick_env("VOL_POPDEX_AGENT_PRIVATE_KEY", &["POPDEX_AGENT_PRIVATE_KEY"]);
            match PopDexVenue::new(
                cfg.venues.mainnet,
                main_addr.as_deref(),
                agent_pk.as_deref(),
                cfg.venues.popdex_max_reqs_per_10s,
                specs.clone(),
                bbos.clone(),
            ) {
                Ok(v) => {
                    info!(
                        "[vol-bot] PopDEX venue ready (creds={}, parity=Odd, cap={}/10s)",
                        v.has_credentials(),
                        cfg.venues.popdex_max_reqs_per_10s
                    );
                    venues.insert(VenueId::PopDex, Arc::new(v));
                }
                Err(e) => warn!("[vol-bot] PopDEX init failed: {e}"),
            }
        }
        if cfg.venues.binance_leader {
            binance_leader = Some(Arc::new(BinanceFuturesLeader::new(bbos.clone())));
        }
    }

    let dry_run = !args.live && !args.sim;
    let risk = GlobalRiskConfig {
        min_free_margin_open_ratio: cfg.risk.min_free_margin_open_ratio,
        emergency_free_margin_ratio: cfg.risk.emergency_free_margin_ratio,
        max_global_daily_burn_usd: cfg.risk.max_global_daily_burn_usd,
        static_exclusions: parse_exclusions(&cfg.risk.excluded_venue_symbols),
        dry_run,
    };

    info!(
        "[vol-bot] mode={} | shared_api_mode={} | exclusions={} | bind=http://{}",
        if args.sim {
            "SIM"
        } else if dry_run {
            "DRY-RUN (safe read-only)"
        } else {
            "LIVE"
        },
        cfg.venues.shared_api_mode,
        risk.static_exclusions.len(),
        bind_addr
    );

    let (engine, handle) = VolEngine::new(
        venues,
        binance_leader,
        specs,
        bbos,
        store,
        risk,
        args.sim,
        cfg.server.reconcile_interval_secs,
        None,
    )?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    // Spawn Web UI & REST API server
    let app = vol_web::router(handle);
    let listener = tokio::net::TcpListener::bind(bind_addr).await?;
    let mut web_sd = shutdown_rx.clone();
    tokio::spawn(async move {
        let server = axum::serve(listener, app).with_graceful_shutdown(async move {
            let _ = web_sd.changed().await;
        });
        if let Err(e) = server.await {
            warn!("[vol-web] server error: {e}");
        }
    });

    // Spawn SIGINT + SIGTERM handler for clean shutdown (both interactive Ctrl-C and systemd/kill)
    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut sigterm = signal(SignalKind::terminate()).expect("SIGTERM handler");
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    info!("[vol-bot] SIGINT received; initiating graceful shutdown...");
                }
                _ = sigterm.recv() => {
                    info!("[vol-bot] SIGTERM received; initiating graceful shutdown...");
                }
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
            info!("[vol-bot] Ctrl-C received; initiating graceful shutdown...");
        }
        let _ = shutdown_tx.send(true);
    });

    engine.run(shutdown_rx).await
}
