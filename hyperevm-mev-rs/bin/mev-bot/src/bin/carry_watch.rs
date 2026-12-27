//! Public market data only. Each command emits a single timestamped snapshot.
use anyhow::{ensure, Context, Result};
use chrono::Utc;
use clap::Parser;
use mev_core::{
    abi::{
        call_l2_block_number, decode_slot0, encode_u256_u128, parse_address, read_u128_word,
        read_u64_word, Call3, SEL_SLOT0,
    },
    arb::{L2BookSnapshot, L2Level},
    config::ShadowConfig,
    tx::keccak256,
};
use mev_scanner::rpc::EvmRpcClient;
use reqwest::Client;
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Parser)]
struct Args {
    #[arg(long,default_value_t=500,value_parser=clap::value_parser!(u64).range(10..=5000))]
    usdc: u64,
    #[arg(long, default_value_t = 7.)]
    spot_fee_bp: f64,
    #[arg(long, default_value_t = 4.5)]
    perp_fee_bp: f64,
    #[arg(long, default_value = "config/shadow.toml")]
    config: String,
}

async fn info(client: &Client, q: Value) -> Result<Value> {
    Ok(client
        .post("https://api.hyperliquid.xyz/info")
        .json(&q)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?)
}
fn num(x: &Value) -> Result<f64> {
    let v = x
        .as_str()
        .context("expected numeric string")?
        .parse::<f64>()?;
    ensure!(v.is_finite(), "non-finite quote");
    Ok(v)
}
fn book(v: &Value, coin: &str) -> Result<L2BookSnapshot> {
    ensure!(v["coin"] == coin, "unexpected instrument");
    let side = |index: usize| -> Result<Vec<L2Level>> {
        let mut out = vec![];
        for x in v["levels"][index]
            .as_array()
            .context("missing order book")?
        {
            let (px, sz) = (num(&x["px"])?, num(&x["sz"])?);
            ensure!(px > 0. && sz > 0., "bad book level");
            out.push(L2Level { px, sz });
        }
        ensure!(
            out.windows(2).all(|w| if index == 0 {
                w[0].px > w[1].px
            } else {
                w[0].px < w[1].px
            }),
            "unsorted book"
        );
        Ok(out)
    };
    let result = L2BookSnapshot {
        ts_ms: v["time"].as_i64().context("no book timestamp")?,
        bids: side(0)?,
        asks: side(1)?,
    };
    ensure!(result.bbo().is_some(), "empty or crossed book");
    Ok(result)
}
fn fill(levels: &[L2Level], mut qty: f64) -> Result<f64> {
    let mut cost = 0.;
    for x in levels {
        let take = qty.min(x.sz);
        cost += take * x.px;
        qty -= take;
        if qty <= 1e-10 {
            return Ok(cost);
        }
    }
    anyhow::bail!("insufficient order book depth")
}
fn funding(rows: &Value, coin: &str, end: i64) -> Result<f64> {
    let mut hours = std::collections::BTreeMap::new();
    for r in rows.as_array().context("missing funding history")? {
        let hour = r["time"].as_i64().context("no settlement time")? / 3600000;
        if hour > end - 168 && hour <= end {
            ensure!(
                r["coin"] == coin && hours.insert(hour, num(&r["fundingRate"])?).is_none(),
                "duplicate or mismatched funding"
            );
        }
    }
    ensure!(
        hours.len() == 168,
        "incomplete 7-day history: {} hours",
        hours.len()
    );
    Ok(hours.values().sum())
}
async fn carry(
    client: &Client,
    args: &Args,
    coin: &str,
    spot: &str,
    decimals: u32,
) -> Result<Value> {
    let hour = Utc::now().timestamp_millis() / 3600000;
    let history = info(
        client,
        json!({"type":"fundingHistory","coin":coin,"startTime":(hour-168)*3600000}),
    )
    .await?;
    let rate = funding(&history, coin, hour)?;
    let (a, b) = tokio::try_join!(
        info(client, json!({"type":"l2Book","coin":spot})),
        info(client, json!({"type":"l2Book","coin":coin}))
    )?;
    let s = book(&a, spot)?;
    let p = book(&b, coin)?;
    let now = Utc::now().timestamp_millis();
    ensure!(
        [s.ts_ms, p.ts_ms].iter().all(|&t| now.abs_diff(t) <= 5000)
            && s.ts_ms.abs_diff(p.ts_ms) <= 1500,
        "stale or asynchronous books"
    );
    let scale = 10u64.checked_pow(decimals).context("invalid precision")? as f64;
    let available = s
        .sweep_buy_with_quote(args.usdc as f64)
        .context("insufficient spot asks")?
        .0;
    let qty = (available * scale).floor() / scale;
    ensure!(qty > 0., "below common lot");
    let spot_in = fill(&s.asks, qty)?;
    let spot_out = fill(&s.bids, qty)?;
    let perp_in = fill(&p.bids, qty)?;
    let perp_out = fill(&p.asks, qty)?;
    let fees = ((spot_in + spot_out) * args.spot_fee_bp + (perp_in + perp_out) * args.perp_fee_bp)
        / 10000.;
    let drag = spot_in - spot_out + perp_out - perp_in;
    let reference = qty * s.bbo().unwrap().mid();
    Ok(
        json!({"coin":coin,"spot":spot,"spot_ms":s.ts_ms,"perp_ms":p.ts_ms,"qty":qty,
        "spot_usdc":spot_in,"short_notional_usdc":perp_in,"entry_basis_bp":(perp_in/spot_in-1.)*1e4,
        "taker_fees_usdc":fees,"roundtrip_book_cost_usdc":drag,"break_even_funding_bp":(drag+fees)/reference*1e4,
        "funding_7d_bp":rate*1e4,"if_repeated_7d_flat_basis_usdc":rate*reference-fees-drag}),
    )
}

async fn spot_carry(c: &Client, args: &Args) -> Result<Vec<Value>> {
    let (spot, perp) = tokio::try_join!(
        info(c, json!({"type":"spotMeta"})),
        info(c, json!({"type":"meta"}))
    )?;
    let tokens = spot["tokens"].as_array().context("missing tokens")?;
    let token = |symbol: &str| {
        tokens
            .iter()
            .find(|x| x["name"] == symbol)
            .context("missing spot token")
    };
    let usdc = token("USDC")?["index"]
        .as_u64()
        .context("missing USDC id")?;
    let mut out = vec![];
    for coin in ["HYPE", "PURR"] {
        let t = token(coin)?;
        let pair = spot["universe"]
            .as_array()
            .context("missing pairs")?
            .iter()
            .find(|x| x["tokens"] == json!([t["index"], usdc]))
            .context("no USDC spot pair")?;
        let p = perp["universe"]
            .as_array()
            .context("missing perps")?
            .iter()
            .find(|x| x["name"] == coin && x["isDelisted"] != true)
            .context("no active perp")?;
        let decimals = t["szDecimals"]
            .as_u64()
            .context("spot lot")?
            .min(p["szDecimals"].as_u64().context("perp lot")?);
        let result = carry(
            c,
            args,
            coin,
            pair["name"].as_str().context("spot symbol")?,
            decimals.try_into()?,
        )
        .await;
        out.push(result.unwrap_or_else(|e| json!({"coin":coin,"error":e.to_string()})));
    }
    Ok(out)
}
async fn staking(path: &str) -> Result<Value> {
    let cfg = ShadowConfig::load(path)?;
    ensure!(cfg.network.chain_id == 999, "expected HyperEVM config");
    let mc = &cfg.network.multicall3_address;
    let rpc = EvmRpcClient::new(cfg.network.default_rpc_url.clone(), mc, 8000)?;
    let mut data = keccak256(b"HYPEToKHYPE(uint256)")[..4].to_vec();
    data.extend_from_slice(&encode_u256_u128(10u128.pow(18)));
    let mut calls = vec![
        call_l2_block_number(999, parse_address(mc)?, false),
        Call3 {
            target: parse_address("0x9209648Ec9D448EF57116B73A2f081835643dc7A")?,
            allow_failure: false,
            call_data: data,
        },
    ];
    let pools: Vec<_> = cfg
        .resolve_pools()?
        .into_iter()
        .filter(|p| p.token0.symbol == "WHYPE" && p.token1.symbol == "kHYPE")
        .collect();
    ensure!(!pools.is_empty(), "no staking pools");
    for p in &pools {
        calls.push(Call3 {
            target: p.address,
            allow_failure: true,
            call_data: SEL_SLOT0.to_vec(),
        });
    }
    let (v, _) = rpc.multicall3_aggregate3(&calls).await?;
    let minted = read_u128_word(&v[1].return_data, 0)? as f64 / 1e18;
    ensure!(minted > 0., "no mint rate");
    let mut prices = vec![];
    for (p, r) in pools.iter().zip(&v[2..]) {
        if !r.success {
            prices.push(json!({"pool":p.name,"error":"slot0 reverted"}));
            continue;
        }
        let px = (2f64.powi(96) / decode_slot0(&r.return_data, false)?.sqrt_price_x96).powi(2);
        ensure!(px.is_finite() && px > 0., "bad price");
        prices
            .push(json!({"pool":p.name,"gross_premium_bp":(px*minted-1.)*1e4,"hype_per_khype":px}));
    }
    Ok(
        json!({"block":read_u64_word(&v[0].return_data,0)?,"mint_hype_per_khype":1./minted,"pools":prices}),
    )
}
async fn boros(c: &Client) -> Result<Vec<Value>> {
    let mut rows = vec![];
    let mut cursor = String::new();
    for _ in 0..10 {
        let mut req = c
            .get("https://api-boros.pendle.finance/apis/v1/markets")
            .query(&[("limit", "100")]);
        if !cursor.is_empty() {
            req = req.query(&[("resumeToken", cursor.as_str())]);
        }
        let page: Value = req.send().await?.error_for_status()?.json().await?;
        for m in page["results"].as_array().context("bad Boros response")? {
            if m["metadata"]["fundingRateSymbol"] != "hyperliquid-hype"
                || m["metadata"]["isSpreadMarket"] != false
                || m["imData"]["maturity"].as_i64().unwrap_or(0) <= Utc::now().timestamp()
            {
                continue;
            }
            let d = &m["data"];
            let sync = page["syncStatus"]["timestamp"]
                .as_i64()
                .context("missing Boros timestamp")?;
            ensure!(
                Utc::now().timestamp().abs_diff(sync) < 300,
                "stale Boros data"
            );
            rows.push(json!({"id":m["marketId"],"name":m["imData"]["name"],"bid_apr":d["bestBid"],"ask_apr":d["bestAsk"],
                "volume24h":d["volume24h"],"synced_at":page["syncStatus"]["timestamp"]}));
        }
        cursor = page["resumeToken"].as_str().unwrap_or("").into();
        if cursor.is_empty() {
            return Ok(rows);
        }
    }
    anyhow::bail!("incomplete Boros pagination")
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    ensure!(
        [args.spot_fee_bp, args.perp_fee_bp]
            .iter()
            .all(|x| (0.0..=100.0).contains(x)),
        "fee out of range"
    );
    let client = Client::builder().timeout(Duration::from_secs(10)).build()?;
    let (carry, lst, markets) = tokio::join!(
        spot_carry(&client, &args),
        staking(&args.config),
        boros(&client)
    );
    let ok = carry
        .as_ref()
        .is_ok_and(|rows| rows.iter().all(|x| x.get("error").is_none()))
        && lst.as_ref().is_ok_and(|data| {
            data["pools"]
                .as_array()
                .is_some_and(|pools| pools.iter().all(|p| p.get("error").is_none()))
        })
        && markets.is_ok();
    println!(
        "{}",
        json!({"mode":"public_snapshot","ts_ms":Utc::now().timestamp_millis(),"complete":ok,
        "spot_fee_bp":args.spot_fee_bp,"perp_fee_bp":args.perp_fee_bp,
        "carry":carry.map(Value::Array).unwrap_or_else(|e|json!({"error":e.to_string()})),
        "staking":lst.unwrap_or_else(|e|json!({"error":e.to_string()})),
        "boros":markets.map(Value::Array).unwrap_or_else(|e|json!({"error":e.to_string()}))})
    );
    ensure!(ok, "partial snapshot, inspect error fields");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn require_all_hourly_settlements() {
        let mut rows: Vec<_> = (1..=168i64)
            .map(|h| json!({"time":h*3600000+10,"coin":"HYPE","fundingRate":"-0.00001"}))
            .collect();
        assert!((funding(&json!(rows), "HYPE", 168).unwrap() + 0.00168).abs() < 1e-10);
        rows.push(rows[0].clone());
        assert!(funding(&json!(rows), "HYPE", 168).is_err());
        rows.truncate(167);
        assert!(funding(&json!(rows), "HYPE", 168).is_err());
    }
    #[test]
    fn require_depth_for_both_legs() {
        let levels = [L2Level { px: 5., sz: 2. }, L2Level { px: 6., sz: 1. }];
        assert_eq!(fill(&levels, 2.5).unwrap(), 13.);
        assert!(fill(&levels, 3.001).is_err());
    }
    #[test]
    fn mismatched_crossed_or_unsorted_books_are_invalid() {
        let mut v = json!({"coin":"@107","time":100,"levels":[[{"px":"40","sz":"2"}],[{"px":"41","sz":"1"}]]});
        assert!(book(&v, "@107").is_ok());
        assert!(book(&v, "HYPE").is_err());
        v["levels"][1][0]["px"] = json!("39");
        assert!(book(&v, "@107").is_err());
        v["levels"][1] = json!([{"px":"45","sz":"1"},{"px":"44","sz":"1"}]);
        assert!(book(&v, "@107").is_err());
    }
}
