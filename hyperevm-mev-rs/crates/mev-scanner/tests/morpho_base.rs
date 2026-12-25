//! Reproduce the Base USDe/USDC borrower snapshot without signing or broadcasting.
use anyhow::Result;
use mev_core::abi::*;
use mev_core::morpho::{market_calls, AccruedMarket};
use serde_json::{json, Value};

async fn read(block: u64, to: &str, data: Vec<u8>) -> Result<Vec<u8>> {
    let result: Value = reqwest::Client::new()
        .post("https://base-rpc.publicnode.com")
        .timeout(std::time::Duration::from_secs(20))
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "eth_call",
            "params": [{"to": to, "data": format!("0x{}", hex::encode(data))}, format!("{block:#x}")]
        }))
        .send().await?.error_for_status()?.json().await?;
    decode_hex_bytes(result["result"].as_str().expect("archive eth_call failed"))
}

#[tokio::test]
#[ignore = "uses the public Base archive RPC"]
async fn base_does_not_double_count_accrued_interest() -> Result<()> {
    let morpho = "0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb";
    let mc = "0xcA11bde05977b3631167028862bE2a173976CA11";
    let pool = parse_address(morpho)?;
    let id = parse_bytes32("0x54cf9be57fdfa6457a660991907434ff9d295c465a603a50126ff647d50b7354")?;
    let user = parse_address("0x68e7e72938db36a5cbbca7b52c71dbbaadfb8264")?;
    let mp = decode_morpho_market_params(&read(75_134_751, morpho, encode_morpho_id_to_market_params(&id)).await?)?;
    let mut calls = vec![Call3 { target: pool, allow_failure: false, call_data: encode_morpho_market(&id) }];
    calls.extend(market_calls(pool, &id, &mp));
    calls.push(Call3 { target: pool, allow_failure: false, call_data: encode_morpho_position(&id, &user) });
    let results = decode_aggregate3(&read(75_134_751, mc, encode_aggregate3(&calls)).await?)?;
    let before = read_u128_word(&results[0].return_data, 64)?;
    let after = read_u128_word(&results[2].return_data, 64)?;
    let pos = decode_morpho_position(&results[4].return_data)?;
    let market = AccruedMarket::decode(&results[1..4])?;
    let (debt, _, hf) = market.health(&pos, mp.lltv_raw)?;
    println!("borrow assets raw {before} -> {after}, debt {} USDC, HF {hf}", debt / 1e6);
    assert_eq!(before, 226_449_112_681_441);
    assert_eq!(after, before); // Already accrued at this block timestamp.
    assert!((69_550_000.0..69_553_000.0).contains(&(debt / 1e6)));
    assert!((1.005..1.007).contains(&hf));
    Ok(())
}

#[tokio::test]
#[ignore = "uses the public Base archive RPC"]
async fn base_accrues_idle_market_in_a_single_read() -> Result<()> {
    let morpho = "0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb";
    let mc = "0xcA11bde05977b3631167028862bE2a173976CA11";
    let pool = parse_address(morpho)?;
    let id = parse_bytes32("0x8793cf302b8ffd655ab97bd1c695dbd967807e8367a65cb2f4edaf1380ba1bda")?;
    let block = 75_134_752;
    let mp = decode_morpho_market_params(&read(block, morpho, encode_morpho_id_to_market_params(&id)).await?)?;
    let mut calls = vec![Call3 { target: pool, allow_failure: false, call_data: encode_morpho_market(&id) }];
    calls.extend(market_calls(pool, &id, &mp));
    let results = decode_aggregate3(&read(block, mc, encode_aggregate3(&calls)).await?)?;
    AccruedMarket::decode(&results[1..4])?;
    let before = read_u128_word(&results[0].return_data, 64)?;
    let after = read_u128_word(&results[2].return_data, 64)?;
    println!("WETH borrow assets raw {before} -> {after}");
    assert!(after > before);
    Ok(())
}
