use anyhow::Result;
use clap::Parser;
use grid_core::VenueId;
use grid_engine::{AlertConfig, Alerter, EngineLimits, GridEngine};
use grid_store::GridStore;
use grid_venues::{
    arcus::ArcusVenue, bulk::BulkVenue, hyperliquid::HyperliquidVenue, lighter::LighterVenue,
    ondo::OndoVenue, sim::SimVenue, GridVenue, SharedBbos, SharedSpecs,
};
use parking_lot::RwLock;
use serde::Deserialize;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::watch;
use tracing::{info, warn};

#[derive(Parser, Debug)]
#[command(name = "grid-bot", about = "Self-healing Rust multi-venue perp grid engine")]
struct Args {
    /// Path to grid.toml configuration file
    #[arg(long, default_value = "config/grid.toml")]
    config: PathBuf,
    /// Optional .env file with API keys (separate from perp-arb-rs!)
    #[arg(long)]
    env_file: Option<PathBuf>,
    /// Override SQLite database path
    #[arg(long)]
    db: Option<PathBuf>,
    /// Override HTTP Web UI / API bind address
    #[arg(long)]
    bind: Option<String>,
    /// Explicitly enable live order dispatch (default: safe dry-run mode!)
    #[arg(long, default_value_t = false)]
    live: bool,
    /// Enable in-memory simulation venue
    #[arg(long, default_value_t = false)]
    sim: bool,
}

#[derive(Debug, Default, Deserialize)]
struct FileConfig {
    #[serde(default)]
    server: ServerSection,
    #[serde(default)]
    limits: LimitsSection,
    #[serde(default)]
    venues: VenuesSection,
    #[serde(default)]
    alerts: AlertConfig,
}

#[derive(Debug, Deserialize)]
struct ServerSection {
    #[serde(default = "default_bind")]
    bind: String,
    #[serde(default = "default_db")]
    db_path: String,
    #[serde(default = "default_lighter_so")]
    lighter_so_path: String,
}

impl Default for ServerSection {
    fn default() -> Self {
        Self {
            bind: default_bind(),
            db_path: default_db(),
            lighter_so_path: default_lighter_so(),
        }
    }
}

fn default_bind() -> String {
    "127.0.0.1:8789".into()
}
fn default_db() -> String {
    "data/perp-grid.sqlite3".into()
}
fn default_lighter_so() -> String {
    "vendor/lighter/lighter-signer-linux-amd64.so".into()
}

#[derive(Debug, Deserialize)]
struct LimitsSection {
    #[serde(default = "default_max_grid")]
    max_grid_margin_usd: f64,
    #[serde(default = "default_max_total")]
    max_total_margin_usd: f64,
    #[serde(default = "default_reconcile")]
    reconcile_interval_secs: u64,
    #[serde(default = "default_accounting")]
    accounting_interval_secs: u64,
    #[serde(default = "default_degraded_alert")]
    degraded_alert_after_secs: u64,
    #[serde(default = "default_max_twe")]
    max_venue_twe: f64,
    #[serde(default = "default_min_free_ratio")]
    min_venue_free_margin_ratio: f64,
}

impl Default for LimitsSection {
    fn default() -> Self {
        Self {
            max_grid_margin_usd: default_max_grid(),
            max_total_margin_usd: default_max_total(),
            reconcile_interval_secs: default_reconcile(),
            accounting_interval_secs: default_accounting(),
            degraded_alert_after_secs: default_degraded_alert(),
            max_venue_twe: default_max_twe(),
            min_venue_free_margin_ratio: default_min_free_ratio(),
        }
    }
}

fn default_max_grid() -> f64 {
    10_000.0
}
fn default_max_total() -> f64 {
    50_000.0
}
fn default_reconcile() -> u64 {
    15
}
fn default_accounting() -> u64 {
    300
}
fn default_degraded_alert() -> u64 {
    300
}
fn default_max_twe() -> f64 {
    4.0
}
fn default_min_free_ratio() -> f64 {
    0.20
}

#[derive(Debug, Deserialize)]
struct VenuesSection {
    #[serde(default = "default_true")]
    bulk: bool,
    #[serde(default = "default_true")]
    hyperliquid: bool,
    #[serde(default = "default_true")]
    lighter: bool,
    #[serde(default)]
    lighter_rh: bool,
    #[serde(default = "default_true")]
    arcus: bool,
    #[serde(default = "default_true")]
    ondo: bool,
    #[serde(default = "default_true")]
    mainnet: bool,
}

impl Default for VenuesSection {
    fn default() -> Self {
        Self {
            bulk: true,
            hyperliquid: true,
            lighter: true,
            lighter_rh: false,
            arcus: true,
            ondo: true,
            mainnet: true,
        }
    }
}

fn default_true() -> bool {
    true
}

fn env_opt(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,grid_engine=info,grid_venues=info,grid_web=info".into()),
        )
        .init();

    let args = Args::parse();
    if let Some(ref env_path) = args.env_file {
        if env_path.exists() {
            dotenvy::from_path(env_path)?;
            info!("loaded env file {:?}", env_path);
        }
    }

    let file_cfg: FileConfig = if args.config.exists() {
        let raw = std::fs::read_to_string(&args.config)?;
        toml::from_str(&raw)?
    } else {
        warn!("config {:?} not found; using defaults", args.config);
        FileConfig::default()
    };

    let db_path = args
        .db
        .unwrap_or_else(|| PathBuf::from(&file_cfg.server.db_path));
    let bind_str = args.bind.unwrap_or_else(|| file_cfg.server.bind.clone());
    let bind_addr: SocketAddr = bind_str.parse()?;

    let store = Arc::new(GridStore::open(&db_path)?);
    let specs: SharedSpecs = Arc::new(RwLock::new(HashMap::new()));
    let bbos: SharedBbos = Arc::new(RwLock::new(HashMap::new()));

    let mut venues: HashMap<VenueId, Arc<dyn GridVenue>> = HashMap::new();
    let mainnet = file_cfg.venues.mainnet;

    if args.sim {
        venues.insert(
            VenueId::Sim,
            Arc::new(SimVenue::new(specs.clone(), bbos.clone(), 10_000.0)),
        );
    }

    if file_cfg.venues.bulk {
        let owner = env_opt("GRID_BULK_OWNER").or_else(|| env_opt("BULK_OWNER"));
        let secret = env_opt("GRID_BULK_SECRET").or_else(|| env_opt("BULK_SECRET"));
        match BulkVenue::new(mainnet, owner, secret.as_deref(), specs.clone(), bbos.clone()) {
            Ok(v) => {
                venues.insert(VenueId::Bulk, Arc::new(v));
            }
            Err(e) => warn!("[bulk] init skipped: {e}"),
        }
    }

    if file_cfg.venues.hyperliquid {
        let addr = env_opt("GRID_HL_ACCOUNT_ADDRESS").or_else(|| env_opt("HL_ACCOUNT_ADDRESS"));
        let pk = env_opt("GRID_HL_PRIVATE_KEY");
        match HyperliquidVenue::new(mainnet, addr, pk.as_deref(), specs.clone(), bbos.clone()) {
            Ok(v) => {
                venues.insert(VenueId::Hyperliquid, Arc::new(v));
            }
            Err(e) => warn!("[hyperliquid] init skipped: {e}"),
        }
    }

    if file_cfg.venues.lighter {
        let acct = env_opt("GRID_LIGHTER_ACCOUNT_INDEX").and_then(|s| s.parse::<i64>().ok());
        let kidx = env_opt("GRID_LIGHTER_API_KEY_INDEX").and_then(|s| s.parse::<i32>().ok());
        let pk = env_opt("GRID_LIGHTER_API_PRIVATE_KEY");
        let so = Path::new(&file_cfg.server.lighter_so_path);
        match LighterVenue::new(
            VenueId::Lighter,
            Some(so),
            acct,
            kidx,
            pk.as_deref(),
            specs.clone(),
            bbos.clone(),
        ) {
            Ok(v) => {
                venues.insert(VenueId::Lighter, Arc::new(v));
            }
            Err(e) => warn!("[lighter] init skipped: {e}"),
        }
    }

    if file_cfg.venues.lighter_rh {
        let acct = env_opt("GRID_LIGHTER_RH_ACCOUNT_INDEX").and_then(|s| s.parse::<i64>().ok());
        let kidx = env_opt("GRID_LIGHTER_RH_API_KEY_INDEX").and_then(|s| s.parse::<i32>().ok());
        let pk = env_opt("GRID_LIGHTER_RH_API_PRIVATE_KEY");
        let so = Path::new(&file_cfg.server.lighter_so_path);
        match LighterVenue::new(
            VenueId::LighterRh,
            Some(so),
            acct,
            kidx,
            pk.as_deref(),
            specs.clone(),
            bbos.clone(),
        ) {
            Ok(v) => {
                venues.insert(VenueId::LighterRh, Arc::new(v));
            }
            Err(e) => warn!("[lighter_rh] init skipped: {e}"),
        }
    }

    if file_cfg.venues.arcus {
        let addr = env_opt("GRID_ARCUS_ADDRESS");
        let key = env_opt("GRID_ARCUS_API_KEY");
        let sec = env_opt("GRID_ARCUS_SECRET_KEY");
        let aidx = env_opt("GRID_ARCUS_ACCOUNT_INDEX")
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        match ArcusVenue::new(
            addr.as_deref(),
            key.as_deref(),
            sec.as_deref(),
            aidx,
            specs.clone(),
            bbos.clone(),
        ) {
            Ok(v) => {
                venues.insert(VenueId::Arcus, Arc::new(v));
            }
            Err(e) => warn!("[arcus] init skipped: {e}"),
        }
    }

    if file_cfg.venues.ondo {
        let key = env_opt("GRID_ONDO_API_KEY").or_else(|| env_opt("ONDO_API_KEY"));
        let sec = env_opt("GRID_ONDO_API_SECRET").or_else(|| env_opt("ONDO_API_SECRET"));
        match OndoVenue::new(
            mainnet,
            key.as_deref(),
            sec.as_deref(),
            specs.clone(),
            bbos.clone(),
        ) {
            Ok(v) => {
                venues.insert(VenueId::Ondo, Arc::new(v));
            }
            Err(e) => warn!("[ondo] init skipped: {e}"),
        }
    }

    let mut alert_cfg = file_cfg.alerts;
    if alert_cfg.telegram_bot_token.is_none() {
        alert_cfg.telegram_bot_token = env_opt("GRID_TELEGRAM_BOT_TOKEN");
    }
    if alert_cfg.telegram_chat_id.is_none() {
        alert_cfg.telegram_chat_id = env_opt("GRID_TELEGRAM_CHAT_ID");
    }
    if alert_cfg.webhook_url.is_none() {
        alert_cfg.webhook_url = env_opt("GRID_ALERT_WEBHOOK_URL");
    }
    let alerter = Arc::new(Alerter::new(alert_cfg));

    let limits = EngineLimits {
        live_trading: args.live,
        max_grid_margin_usd: file_cfg.limits.max_grid_margin_usd,
        max_total_margin_usd: file_cfg.limits.max_total_margin_usd,
        reconcile_interval_secs: file_cfg.limits.reconcile_interval_secs,
        accounting_interval_secs: file_cfg.limits.accounting_interval_secs,
        degraded_alert_after_secs: file_cfg.limits.degraded_alert_after_secs,
        max_venue_twe: file_cfg.limits.max_venue_twe,
        min_venue_free_margin_ratio: file_cfg.limits.min_venue_free_margin_ratio,
    };

    let engine = GridEngine::new(limits, venues, specs, bbos, store, alerter);
    engine.init().await?;

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    engine.spawn_background(shutdown_rx.clone());

    let web_engine = Arc::clone(&engine);
    let web_sd = shutdown_rx.clone();
    let web_task = tokio::spawn(async move {
        if let Err(e) = grid_web::serve(web_engine, bind_addr, web_sd).await {
            tracing::error!("grid-web error: {e}");
        }
    });

    info!(
        "perp-grid-rs ready! mode={} web=http://{} db={:?}",
        if args.live { "LIVE" } else { "DRY-RUN" },
        bind_addr,
        db_path
    );

    // Graceful shutdown: NEVER cancels or flattens resting exchange orders!
    // Next startup seamlessly adopts all resting orders & positions in <2s.
    tokio::signal::ctrl_c().await?;
    info!("Shutdown signal received — preserving all resting orders & positions on exchange...");
    let _ = shutdown_tx.send(true);
    let _ = web_task.await;
    info!("perp-grid-rs exited cleanly.");
    Ok(())
}
