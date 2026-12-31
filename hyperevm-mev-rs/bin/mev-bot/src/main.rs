use anyhow::{bail, Result};
use clap::Parser;
use mev_core::config::ShadowConfig;
use mev_scanner::run_shadow_scanner;
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "mev-bot",
    about = "HyperEVM MEV & Lending Liquidation Scanner (Stage 0: 100% Read-Only Shadow Mode)"
)]
struct Cli {
    /// Path to shadow scanner TOML config
    #[arg(long, default_value = "config/shadow.toml")]
    config: PathBuf,

    /// Stage 0 Shadow Mode (strictly read-only, $0 capital, no private keys)
    #[arg(long)]
    shadow: bool,

    /// Disallowed in Stage 0 (guardrail against accidental live execution)
    #[arg(long)]
    live: bool,

    /// Optional bounded runtime in seconds (omit for continuous daemon mode)
    #[arg(long)]
    duration_secs: Option<u64>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = dotenvy::dotenv();

    let env_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_target(false)
        .compact()
        .init();

    let cli = Cli::parse();
    let _ = cli.shadow;

    let cfg = ShadowConfig::load(&cli.config)?;
    if cli.live && !cfg.execution.enabled {
        bail!(
            "--live requires [execution] enabled = true and liquidator_contract configured in {}",
            cli.config.display()
        );
    }

    let private_key_opt = if cli.live && cfg.execution.enabled && !cfg.execution.dry_run {
        std::env::var("LIQUIDATOR_PRIVATE_KEY")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    } else {
        None
    };

    let rpc_url = std::env::var(&cfg.network.rpc_env_var)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| cfg.network.default_rpc_url.clone());

    let evm_ws_url = if cfg.network.use_evm_ws {
        cfg.network
            .cold_ws_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                std::env::var(&cfg.network.ws_env_var)
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
    } else {
        None
    };

    let hc_ws_url = std::env::var("HYPERCORE_WS_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| cfg.network.hypercore_ws_url.clone());

    run_shadow_scanner(
        cfg,
        rpc_url,
        evm_ws_url,
        hc_ws_url,
        cli.duration_secs,
        cli.live,
        private_key_opt,
    )
    .await
}
