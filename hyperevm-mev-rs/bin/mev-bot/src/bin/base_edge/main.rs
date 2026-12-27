//! Base event-driven residual price study. No signer, execution flag, or transaction submission.
mod reader;
mod routes;
mod trigger;
use anyhow::{ensure, Context, Result};
use clap::Parser;
use futures_util::{stream, StreamExt};
use mev_core::{
    abi::{decode_slot0, Call3Result},
    config::ShadowConfig,
};
use mev_scanner::executor::compute_dynamic_gas_bid;
use reader::Reader;
use routes::*;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

#[derive(Parser)]
#[command(about = "Read-only Base two-pool and PSM quote study. JSONL to stdout.")]
struct Args {
    #[arg(long, default_value = "config/base.toml")]
    config: String,
    /// Probe a USDC ERC-4626 vault without assuming secondary liquidity or holder rights.
    #[arg(long, conflicts_with_all=["blocks","recent_blocks","watch_secs"])]
    vault: Option<String>,
    #[arg(long, requires = "vault")]
    vault_owner: Option<String>,
    /// Replay block numbers (comma separated). Without a mode, read the current block once.
    #[arg(long,value_delimiter=',',conflicts_with_all=["recent_blocks","watch_secs"])]
    blocks: Vec<u64>,
    #[arg(long, value_enum, default_value = "btc")]
    market: Market,
    #[arg(long, value_delimiter = ',', default_value = "100,500,2500")]
    sizes: Vec<u64>,
    /// Historical follow-ups at fixed block offsets. Every direction remains separately identifiable.
    #[arg(long, value_delimiter = ',', default_value = "0,1,5")]
    offsets: Vec<u64>,
    /// Discover triggers from a bounded recent window on both markets.
    #[arg(long,value_parser=clap::value_parser!(u64).range(1..=20000),conflicts_with="watch_secs")]
    recent_blocks: Option<u64>,
    /// Use a historical window ending at this block instead of the latest safe height.
    #[arg(long, requires = "recent_blocks")]
    through_block: Option<u64>,
    /// Only list trigger blocks, without quoting. Includes the covered range for resumable audits.
    #[arg(long, requires = "recent_blocks")]
    discover: bool,
    #[arg(long, requires = "discover", conflicts_with = "through_block")]
    since_block: Option<u64>,
    /// Limit the log subscription and history to cbBTC/USDC.
    #[arg(long)]
    btc_only: bool,
    /// Listen to filtered WS logs on both markets (BASE_EDGE_WS). Zero runs until interrupted.
    #[arg(long)]
    watch_secs: Option<u64>,
    #[arg(long,default_value_t=10000,value_parser=clap::value_parser!(u64).range(1..=100000000))]
    swap_min_usdc: u64,
    /// Gas scenario for the complete transaction. Not the cost reported by QuoterV2.
    #[arg(long,default_value_t=700000,value_parser=clap::value_parser!(u64).range(1..=10000000))]
    gas_units: u64,
    /// Scenario cost per trade for L1 data, flash funding and other expenses, in USDC cents.
    #[arg(long, default_value_t = 5)]
    extra_cents: u32,
}

struct Study {
    args: Args,
    cfg: ShadowConfig,
    rpc: Reader,
}

fn gas_inputs(header: &Value, price: &Call3Result) -> Result<(u64, f64)> {
    ensure!(price.success, "missing WETH quote");
    let base = reader::quantity(&header["baseFeePerGas"])?;
    ensure!(base > 0, "zero Base fee in header");
    // WETH is token0, USDC token1.
    let eth =
        (decode_slot0(&price.return_data, false)?.sqrt_price_x96 / 2f64.powi(96)).powi(2) * 1e12;
    ensure!(eth.is_finite() && eth > 0.0, "bad WETH reference");
    Ok((base, eth))
}

impl Study {
    async fn quote(&self, block: u64, market: Market, event_hash: Option<&str>) -> Result<Value> {
        let started = Instant::now();
        let routes = market.routes(&self.args.sizes);
        let mut calls = vec![call(ETH_USDC, "slot0()", &[])?];
        if market == Market::Usds {
            calls.extend(psm_reserves()?);
        }
        let prefix = calls.len();
        for r in &routes {
            calls.push(r.quote(true, r.input)?);
        }
        // With a log hash the first quote need not wait for the block header.
        let (header, first) = if let Some(hash) = event_hash {
            let expected = json!(hash);
            let (header, quotes) = tokio::try_join!(
                self.rpc.header(block),
                self.rpc.batch(block, &expected, calls)
            )?;
            ensure!(header["hash"] == expected, "invalidated trigger block");
            (header, quotes)
        } else {
            let header = self.rpc.header(block).await?;
            let quotes = self.rpc.batch(block, &header["hash"], calls).await?;
            (header, quotes)
        };
        let hash = &header["hash"];
        let (base, eth) = gas_inputs(&header, &first[0])?;
        let mut valid = vec![];
        let mut sells = vec![];
        let mut rows = vec![];
        for (route, reply) in routes.iter().zip(&first[prefix..]) {
            match number(reply) {
                Ok(q) if q > 0 => {
                    sells.push(route.quote(false, q)?);
                    valid.push((route, q));
                }
                _ => rows.push(json!({"route":route,"status":"buy_failed"})),
            }
        }
        let extra = self.args.extra_cents as f64 / 100.;
        if !sells.is_empty() {
            let second = self.rpc.batch(block, hash, sells).await?;
            for ((route, q), reply) in valid.into_iter().zip(second) {
                let Some(output) = number(&reply)
                    .ok()
                    .filter(|v| *v > 0 && *v <= u64::MAX as u128)
                else {
                    rows.push(json!({"route":route,"status":"sell_failed"}));
                    continue;
                };
                if let Err(e) = check_liquidity(*route, q, output, &first[1..prefix]) {
                    rows.push(json!({"route":route,"status":"inventory_unavailable","reason":e.to_string()}));
                    continue;
                }
                let gross = (output as i128 - route.input as i128) as f64 / 1e6;
                let bid = compute_dynamic_gas_bid(
                    gross - extra,
                    base,
                    self.args.gas_units,
                    eth,
                    &self.cfg.execution,
                );
                rows.push(json!({"route":route,"intermediate_raw":q.to_string(),"output_raw":output.to_string(),
                    "gross_usdc":gross,"gas_usd":bid.map(|g|g.est_gas_usd),"scenario_net_usd":bid.map(|g|g.net_after_gas_usd),
                    "status":if bid.is_some(){"candidate"}else{"below_gate"}}));
            }
        }
        Ok(
            json!({"block":block,"block_hash":hash,"timestamp_ms":reader::quantity(&header["timestampMs"]).ok(),"market":market,"basefee_wei":base,"eth_usdc":eth,"gas_units":self.args.gas_units,
            "extra_usdc":extra,"min_net_usd":self.cfg.execution.min_net_profit_usd,"rows":rows,"quote_ms":started.elapsed().as_millis()}),
        )
    }

    async fn event(&self, event: trigger::Event, live: bool) -> Result<Value> {
        let start = Instant::now();
        let received = chrono::Utc::now().timestamp_millis();
        let mut samples = vec![];
        let mut offsets = BTreeSet::from([0]);
        if !live {
            offsets.extend(&self.args.offsets);
        }
        for delay in offsets {
            let b = event.block.checked_add(delay).context("block overflow")?;
            let snapshot = self
                .rpc_retry(
                    b,
                    event.market,
                    live,
                    if delay == 0 {
                        event.hash.as_deref()
                    } else {
                        None
                    },
                )
                .await?;
            samples.push(snapshot);
        }
        let latency = if live {
            start.elapsed().as_millis() as u64
        } else {
            samples[0]["quote_ms"].as_u64().unwrap_or_default()
        };
        let mut head = None;
        if live {
            let mut now = self.rpc.head().await?;
            // WS logs can race the HTTP provider's cached head. Never treat an older
            // HTTP height as evidence that a route survived.
            for delay in [40, 80] {
                if now >= event.block {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(delay)).await;
                now = self.rpc.head().await?;
            }
            ensure!(now >= event.block, "HTTP provider behind event");
            head = Some(now);
            if now > event.block {
                samples.push(self.quote(now, event.market, None).await?);
            }
        }
        Ok(
            json!({"mode":if live{"shadow"}else{"replay"},"trigger":event,"observed_ms":received,"samples":samples,"elapsed_ms":start.elapsed().as_millis(),"first_pass_ms":latency,"head_after_quote":head}),
        )
    }
    async fn rpc_retry(&self, b: u64, m: Market, live: bool, hash: Option<&str>) -> Result<Value> {
        let mut result = self.quote(b, m, hash).await;
        if result.is_err() {
            tokio::time::sleep(Duration::from_millis(if live { 60 } else { 500 })).await;
            result = self.quote(b, m, hash).await;
        }
        result.with_context(|| format!("quote failed at {b} {m:?}"))
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(
        !args.sizes.is_empty()
            && args.sizes.len() <= 6
            && args.sizes.iter().all(|n| (1..=5000).contains(n))
            && args.sizes.iter().collect::<BTreeSet<_>>().len() == args.sizes.len(),
        "expected 1-6 distinct sizes within 1..5000 USDC"
    );
    ensure!(
        args.offsets.len() <= 10 && args.offsets.iter().all(|n| *n <= 100),
        "invalid offsets"
    );
    let cfg = ShadowConfig::load(&args.config)?;
    ensure!(cfg.network.chain_id == 8453, "expected Base config");
    let url = std::env::var("BASE_EDGE_RPC").unwrap_or_else(|_| {
        cfg.network
            .cold_rpc_url
            .clone()
            .unwrap_or_else(|| cfg.network.default_rpc_url.clone())
    });
    ensure!(
        args.sizes
            .iter()
            .all(|&v| v as f64 <= cfg.scanner.max_notional_usd),
        "size exceeds scanner budget"
    );
    let rpc = Reader::new(url, cfg.network.multicall3_address.clone())?;
    rpc.verify().await?;
    if let Some(v) = &args.vault {
        println!(
            "{}",
            preview_vault(
                &rpc,
                v,
                args.vault_owner.as_deref(),
                &args.sizes,
                rpc.head().await?
            )
            .await?
        );
        return Ok(());
    }
    let study = Study { rpc, cfg, args };
    if let Some(secs) = study.args.watch_secs {
        return trigger::watch(&study, secs).await;
    }
    let events = if let Some(depth) = study.args.recent_blocks {
        let (start, end, safe, events) = trigger::recent(&study, depth).await?;
        if study.args.discover {
            println!(
                "{}",
                json!({"mode":"scan","from":start,"to":end,"safe":safe,"events":events})
            );
            return Ok(());
        }
        events
    } else if study.args.blocks.is_empty() {
        let head = study.rpc.head().await?;
        println!(
            "{}",
            json!({"mode":"snapshot","samples":[study.quote(head,study.args.market,None).await?]})
        );
        return Ok(());
    } else {
        study
            .args
            .blocks
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|block| trigger::Event {
                block,
                market: study.args.market,
                kind: "manual",
                hash: None,
            })
            .collect()
    };
    let mut results = stream::iter(events)
        .map(|e| study.event(e, false))
        .buffered(3);
    let mut failed = 0;
    while let Some(r) = results.next().await {
        match r {
            Ok(record) => println!("{record}"),
            Err(e) => {
                failed += 1;
                eprintln!("{e:#}")
            }
        }
    }
    ensure!(failed == 0, "{failed} incomplete event(s)");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn never_assume_zero_fee_or_missing_price() {
        let mut price = Call3Result {
            success: true,
            return_data: vec![0; 64],
        };
        price.return_data[21] = 1;
        assert!(gas_inputs(&json!({"baseFeePerGas":"0x0"}), &price).is_err());
        let header = json!({"baseFeePerGas":"0x81f406"});
        assert_eq!(gas_inputs(&header, &price).unwrap().0, 8516614);
        price.success = false;
        assert!(gas_inputs(&header, &price).is_err());
    }
    #[test]
    fn modes_are_exclusive_and_no_live_flag() {
        assert!(Args::try_parse_from(["base_edge", "--live"]).is_err());
        assert!(
            Args::try_parse_from(["base_edge", "--blocks", "1", "--watch-secs", "10"]).is_err()
        );
        assert!(
            Args::try_parse_from(["base_edge", "--vault", "x", "--recent-blocks", "100"]).is_err()
        );
    }
}

#[cfg(test)]
mod archive_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "uses the public Base archive RPC"]
    async fn exact_archived_quotes_and_psm_event() -> Result<()> {
        let mut args = Args::try_parse_from([
            "base_edge",
            "--sizes",
            "500",
            "--recent-blocks",
            "1",
            "--through-block",
            "65502081",
            "--swap-min-usdc",
            "1000",
        ])?;
        args.config = format!("{}/../../config/base.toml", env!("CARGO_MANIFEST_DIR"));
        let cfg = ShadowConfig::load(&args.config)?;
        let rpc = Reader::new(
            cfg.network.cold_rpc_url.clone().unwrap(),
            cfg.network.multicall3_address.clone(),
        )?;
        rpc.verify().await?;
        let mut study = Study { args, cfg, rpc };
        let mut events = trigger::recent(&study, 1).await?.3;
        assert_eq!(events.len(), 1);
        let record = study.event(events.pop().unwrap(), false).await?;
        let samples = record["samples"].as_array().unwrap();
        assert_eq!(samples[0]["basefee_wei"], 8516614);
        for (sample, expected) in samples.iter().zip(["504178433", "506467280", "499007474"]) {
            let row = sample["rows"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["route"]["buy"] == "Aero")
                .unwrap();
            assert_eq!(row["output_raw"], expected);
        }
        study.args.through_block = Some(75443582);
        let mut events = trigger::recent(&study, 1).await?.3;
        assert_eq!(events.len(), 1);
        let e = events.pop().unwrap();
        assert_eq!(e.kind, "psm");
        let u = study.quote(e.block, e.market, e.hash.as_deref()).await?;
        assert_eq!(u["rows"].as_array().unwrap().len(), 4);
        assert!(u["rows"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["status"] == "below_gate"));
        Ok(())
    }
}
