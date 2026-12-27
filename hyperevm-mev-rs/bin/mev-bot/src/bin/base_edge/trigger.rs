use super::*;
use futures_util::SinkExt;
use mev_core::{
    abi::{decode_hex_bytes, TOPIC_AAVE_V3_LIQUIDATION_CALL, TOPIC_MORPHO_LIQUIDATE},
    tx::keccak256,
};
use reader::quantity;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use tokio_tungstenite::{connect_async, tungstenite::Message};

const MORPHO: &str = "0xbbbbbbbbbb9cc5e90e3b3af64bdaf62c37eeffcb";
const AAVE: &str = "0xa238dd80c259a72e81d7e4664a9801593f98d1c5";
const MARKET_ID: &str = "0x9103c3b4e834476c9a62ea009ba2c884ee42e94e6e314a26f04d312434191836";
fn swap_topic() -> String {
    format!(
        "0x{}",
        hex::encode(keccak256(
            b"Swap(address,address,int256,int256,uint160,uint128,int24)"
        ))
    )
}
fn psm_topic() -> String {
    format!(
        "0x{}",
        hex::encode(keccak256(
            b"Swap(address,address,address,address,uint256,uint256,uint256)"
        ))
    )
}
#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub block: u64,
    pub hash: Option<String>,
    pub market: Market,
    pub kind: &'static str,
}

fn filter(btc: bool) -> Value {
    if btc {
        return json!({"address":[BTC_UNI,BTC_AERO,MORPHO,AAVE],
        "topics":[[swap_topic(),TOPIC_AAVE_V3_LIQUIDATION_CALL,TOPIC_MORPHO_LIQUIDATE]]});
    }
    json!({"address":[BTC_UNI,BTC_AERO,USD_UNI,USD_AERO,MORPHO,AAVE,PSM],
    "topics":[[swap_topic(),psm_topic(),TOPIC_AAVE_V3_LIQUIDATION_CALL,TOPIC_MORPHO_LIQUIDATE]]})
}
fn amount(data: &str, index: usize) -> Result<u128> {
    let raw = decode_hex_bytes(data)?;
    let word = raw
        .get(index * 32..index * 32 + 32)
        .context("truncated swap")?;
    let sign = if word[16] & 128 == 0 { 0 } else { 255 };
    ensure!(word[..16] == [sign; 16], "swap amount outside i128");
    Ok(i128::from_be_bytes(word[16..].try_into()?).unsigned_abs())
}
fn classify(log: &Value, min: u64) -> Result<Option<Event>> {
    if log["removed"] == true {
        return Ok(None);
    }
    let addr = log["address"]
        .as_str()
        .context("missing address")?
        .to_ascii_lowercase();
    let topic = |i: usize| log["topics"][i].as_str().unwrap_or("").to_ascii_lowercase();
    let t = topic(0);
    let (market, kind) = match addr.as_str() {
        MORPHO if t == TOPIC_MORPHO_LIQUIDATE && topic(1) == MARKET_ID => (Market::Btc, "morpho"),
        AAVE if t == TOPIC_AAVE_V3_LIQUIDATION_CALL
            && topic(1) == format!("0x{:0>64}", &BTC[2..])
            && topic(2) == format!("0x{:0>64}", &USDC[2..]) =>
        {
            (Market::Btc, "aave")
        }
        PSM if t == psm_topic() => {
            let token = |addr: &str| format!("0x{:0>64}", &addr[2..]);
            let idx = if topic(1) == token(USDC) && topic(2) == token(USDS) {
                1
            } else if topic(1) == token(USDS) && topic(2) == token(USDC) {
                2
            } else {
                return Ok(None);
            };
            // Receiver is the first non-indexed argument; amounts are unsigned.
            let data = decode_hex_bytes(log["data"].as_str().context("missing PSM data")?)?;
            let value = number(&Call3Result {
                success: true,
                return_data: data
                    .get(idx * 32..(idx + 1) * 32)
                    .context("short PSM log")?
                    .to_vec(),
            })?;
            if value < min as u128 * 1_000_000 {
                return Ok(None);
            }
            (Market::Usds, "psm")
        }
        BTC_AERO | BTC_UNI | USD_AERO | USD_UNI if t == swap_topic() => {
            let btc = addr == BTC_AERO || addr == BTC_UNI;
            // USDC is token0 against cbBTC, token1 against USDS.
            let value = amount(
                log["data"].as_str().context("missing swap data")?,
                usize::from(!btc),
            )?;
            if value < min as u128 * 1_000_000 {
                return Ok(None);
            }
            (if btc { Market::Btc } else { Market::Usds }, "swap")
        }
        _ => return Ok(None),
    };
    Ok(Some(Event {
        block: quantity(&log["blockNumber"])?,
        hash: Some(
            log["blockHash"]
                .as_str()
                .context("missing event hash")?
                .to_ascii_lowercase(),
        ),
        market,
        kind,
    }))
}
fn merge_event(events: &mut HashMap<(Market, u64), Event>, e: Event) -> Result<()> {
    let key = (e.market, e.block);
    if let Some(old) = events.get(&key) {
        ensure!(old.hash == e.hash, "mixed forks in log window");
        if old.kind != "swap" {
            return Ok(());
        }
    }
    events.insert(key, e);
    Ok(())
}

pub async fn recent(study: &Study, depth: u64) -> Result<(u64, u64, u64, Vec<Event>)> {
    let head = study
        .rpc
        .head()
        .await?
        .checked_sub(5)
        .context("chain too short")?;
    let end = head
        .checked_sub(*study.args.offsets.iter().max().unwrap_or(&0))
        .context("bad head")?;
    let safe = end;
    let end = if let Some(last) = study.args.through_block {
        ensure!(
            last <= end,
            "requested block range lacks confirmed follow-ups"
        );
        last
    } else {
        end
    };
    let (start, end) = if let Some(first) = study.args.since_block {
        ensure!(first <= end, "RPC behind requested cursor");
        (first, first.saturating_add(depth - 1).min(end))
    } else {
        (end.checked_sub(depth - 1).context("invalid depth")?, end)
    };
    let mut f = filter(study.args.btc_only);
    f["fromBlock"] = json!(format!("{start:#x}"));
    f["toBlock"] = json!(format!("{end:#x}"));
    let mut events = HashMap::new();
    for log in study.rpc.logs(f).await? {
        if let Some(e) = classify(&log, study.args.swap_min_usdc)? {
            ensure!(
                (start..=end).contains(&e.block),
                "RPC returned event outside requested window"
            );
            if !study.args.btc_only || e.market == Market::Btc {
                merge_event(&mut events, e)?;
            }
        }
    }
    eprintln!(
        "Base {start}..{end}: {} market-block triggers",
        events.len()
    );
    ensure!(
        study.args.discover || events.len() <= 200,
        "too many events, reduce window or raise swap threshold"
    );
    let mut events: Vec<_> = events.into_values().collect();
    events.sort_by_key(|e| e.block);
    Ok((start, end, safe, events))
}

// Bounded single worker. Don't let a burst accumulate a stale queue, or silently
// classify a lost connection as a period with no eligible swaps.
pub async fn watch(study: &Study, secs: u64) -> Result<()> {
    let url =
        std::env::var("BASE_EDGE_WS").context("set BASE_EDGE_WS to a Base websocket endpoint")?;
    let (mut ws, _) = tokio::time::timeout(Duration::from_secs(12), connect_async(url))
        .await?
        .map_err(|_| anyhow::anyhow!("websocket connection failed"))?;
    let request = json!({"jsonrpc":"2.0","id":1,"method":"eth_subscribe","params":["logs",filter(study.args.btc_only)]});
    ws.send(Message::Text(request.to_string())).await?;
    let mut seen = VecDeque::new();
    let mut subscription = None;
    let mut active_block = None;
    let mut last = None;
    let mut pending = None;
    let mut skipped = 0;
    let mut errors = 0;
    let mut completed = 0;
    let mut ping = tokio::time::interval(Duration::from_secs(20));
    let stop = tokio::time::sleep(Duration::from_secs(if secs == 0 {
        u32::MAX as u64
    } else {
        secs
    }));
    tokio::pin!(stop);
    let mut rx = Instant::now();
    let subscribed_by = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(subscribed_by);
    loop {
        tokio::select! {
            _=&mut subscribed_by, if subscription.is_none()=>anyhow::bail!("WS subscription timed out"),
            _=&mut stop=>break,
            _=tokio::signal::ctrl_c()=>break,
            _=ping.tick()=>{
                ensure!(rx.elapsed()<Duration::from_secs(55),"WS stalled, observation gap");
                ws.send(Message::Ping(vec![])).await?;
                if subscription.is_some(){println!("{}",json!({"mode":"heartbeat","rx_ms":rx.elapsed().as_millis()}));}
            }
            res=async {pending.as_mut().unwrap().await},if pending.is_some()=>{
                pending=None;
                let block=active_block.take();
                match res{
                    Ok(v)=>{println!("{v}");completed+=1;}
                    Err(e)=>{
                        errors+=1;
                        println!("{}",json!({"mode":"incomplete","block":block,"error":format!("{e:#}")}));
                        eprintln!("incomplete event: {e:#}");
                    }
                }
            }
            item=ws.next()=>{
                let frame=item.context("WS closed, observation gap")??;
                rx=Instant::now();
                match frame{
                    Message::Close(_)=>anyhow::bail!("WS closed, observation gap"),
                    Message::Ping(_)=>{ws.flush().await?;continue}
                    Message::Text(_)=>{}
                    _=>continue
                }
                let msg:Value=serde_json::from_str(frame.to_text()?)?;
                if msg["id"]==1{
                    subscription=Some(msg["result"].as_str().context("WS subscription rejected")?.to_owned());
                    println!("{}",json!({"mode":"ready"}));
                    eprintln!("Base quote-only subscription ready");
                    continue
                }
                if subscription.is_none() || msg["params"]["subscription"].as_str()!=subscription.as_deref(){continue}
                let log=&msg["params"]["result"];
                if log["removed"]==true{
                    let block=quantity(&log["blockNumber"])?;
                    println!("{}",json!({"mode":"invalidation","block":block,"hash":log["blockHash"]}));
                    seen.retain(|&(_,b)|b!=block);
                    if active_block==Some(block){pending=None;active_block=None;}
                    continue
                }
                if let Some(e)=classify(log,study.args.swap_min_usdc)?{
                    if study.args.btc_only && e.market!=Market::Btc {continue}
                    let key=(e.market,e.block);
                    if seen.contains(&key){continue}
                    seen.push_back(key);
                    if seen.len()>512{seen.pop_front();}
                    if pending.is_some() || last.is_some_and(|t:Instant|t.elapsed()<Duration::from_millis(250)){
                        skipped+=1;
                        println!("{}",json!({"mode":"skipped","trigger":e,"reason":"busy_or_rate_limit"}));
                        continue
                    }
                    last=Some(Instant::now());
                    active_block=Some(e.block);pending=Some(Box::pin(study.event(e,true)));
                }
            }
        }
    }
    ensure!(subscription.is_some(), "no subscription acknowledgement");
    if let Some(block) = active_block {
        println!("{}", json!({"mode":"interrupted","block":block}));
    }
    eprintln!(
        "completed={completed} skipped={skipped} errors={errors} interrupted={}",
        pending.is_some()
    );
    ensure!(errors == 0, "{errors} incomplete observation(s)");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn event(address: &str, t: Value) -> Value {
        json!({"address":address,"topics":t,"blockNumber":"0x2a","blockHash":format!("0x{}", "ab".repeat(32))})
    }
    #[test]
    fn liquidations_win_both_log_orders_and_reorgs_fail_closed() {
        let mut events = HashMap::new();
        let mut e = Event {
            block: 1,
            hash: Some("a".into()),
            kind: "swap",
            market: Market::Btc,
        };
        merge_event(&mut events, e.clone()).unwrap();
        merge_event(
            &mut events,
            Event {
                kind: "aave",
                ..e.clone()
            },
        )
        .unwrap();
        merge_event(&mut events, e.clone()).unwrap();
        assert_eq!(events[&(Market::Btc, 1)].kind, "aave");
        e.hash = Some("b".into());
        assert!(merge_event(&mut events, e).is_err());
        assert_eq!(filter(true)["address"].as_array().unwrap().len(), 4);
    }
    #[test]
    fn watches_only_target_liquidations() {
        let mut m = event(MORPHO, json!([TOPIC_MORPHO_LIQUIDATE, MARKET_ID]));
        assert_eq!(classify(&m, 1).unwrap().unwrap().block, 42);
        m["topics"][1] = json!("other");
        assert!(classify(&m, 1).unwrap().is_none());
        let indexed = |t: &str| format!("0x{:0>64}", &t[2..]);
        let mut a = event(
            AAVE,
            json!([TOPIC_AAVE_V3_LIQUIDATION_CALL, indexed(BTC), indexed(USDC)]),
        );
        assert_eq!(classify(&a, 1).unwrap().unwrap().kind, "aave");
        a["removed"] = json!(true);
        assert!(classify(&a, 1).unwrap().is_none());
        a["removed"] = json!(false);
        a["topics"][1] = json!(indexed(USDS));
        assert!(classify(&a, 1).unwrap().is_none());
    }
    #[test]
    fn psm_filters_other_stables_and_reads_receiver_offset() {
        let indexed = |t: &str| format!("0x{:0>64}", &t[2..]);
        let mut log = event(PSM, json!([psm_topic(), indexed(USDS), indexed(USDC)]));
        log["data"] = json!(format!(
            "0x{:064x}{:064x}{:064x}",
            0,
            5 * 10u128.pow(18),
            5000000
        ));
        assert_eq!(classify(&log, 5).unwrap().unwrap().kind, "psm");
        assert!(classify(&log, 6).unwrap().is_none());
        log["topics"][1] = json!(indexed(BTC));
        assert!(classify(&log, 1).unwrap().is_none());
    }
    #[test]
    fn signed_volume_uses_correct_usdc_side() {
        let mut x = event(USD_UNI, json!([swap_topic()]));
        x["data"] = json!(format!("0x{:064x}{:f>64x}", 12, -500000000i128 as u128));
        assert_eq!(classify(&x, 500).unwrap().unwrap().market, Market::Usds);
        assert!(classify(&x, 501).unwrap().is_none());
        x["address"] = json!(BTC_AERO);
        assert!(classify(&x, 1).unwrap().is_none());
        x["data"] = json!("0xdead");
        assert!(classify(&x, 1).is_err());
    }
}
