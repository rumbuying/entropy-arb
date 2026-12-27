//! Only quote selectors are supported. A quote is not a swap or a promise of settlement.
use anyhow::{ensure, Result};
use mev_core::abi::{
    encode_address_word, encode_u256_u128, parse_address, read_u128_word, Call3, Call3Result,
};
use mev_core::tx::keccak256;
use serde::Serialize;

pub const USDC: &str = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
pub const BTC: &str = "0xcbb7c0000ab88b473b1f5afd9ef808440eed33bf";
pub const USDS: &str = "0x820c137fa70c8691f0e44dc420a5e53c168921dc";
pub const PSM: &str = "0x1601843c5e9bc251a3272907010afa41fa18347e";
const UNI: &str = "0x3d4e44eb1374240ce5f1b871ab261cd16335b76a";
const AERO: &str = "0x254cf9e1e6e233aa1ac962cb9b05b2cfeaae15b0";
pub const BTC_UNI: &str = "0xfbb6eed8e7aa03b138556eedaf5d271a5e1e43ef";
pub const BTC_AERO: &str = "0x4e962bb3889bf030368f56810a9c96b83cb3e778";
pub const USD_UNI: &str = "0x3b42964f167702bd2ce18e7703fe3bd328aff93c";
pub const USD_AERO: &str = "0xa441378a1cb4df371535296e539a1e0def6924e4";
pub const ETH_USDC: &str = "0xd0b53d9277642d899df5c87a3966a349a798f224";

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, clap::ValueEnum, Hash)]
pub enum Market {
    Btc,
    Usds,
}
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub enum Venue {
    Uni,
    Aero,
    Psm,
}
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Route {
    pub market: Market,
    pub buy: Venue,
    pub sell: Venue,
    pub input: u128,
}

pub fn call(target: &str, sig: &str, words: &[[u8; 32]]) -> Result<Call3> {
    let mut data = keccak256(sig.as_bytes())[..4].to_vec();
    for w in words {
        data.extend_from_slice(w);
    }
    Ok(Call3 {
        target: parse_address(target)?,
        allow_failure: true,
        call_data: data,
    })
}

pub fn number(r: &Call3Result) -> Result<u128> {
    ensure!(
        r.success && r.return_data.len() >= 32 && r.return_data[..16] == [0; 16],
        "revert or invalid amount"
    );
    read_u128_word(&r.return_data, 0)
}

impl Market {
    pub fn token(self) -> &'static str {
        match self {
            Self::Btc => BTC,
            Self::Usds => USDS,
        }
    }
    pub fn routes(self, sizes: &[u64]) -> Vec<Route> {
        let mut out = vec![];
        for &size in sizes {
            for (one, two) in match self {
                Self::Btc => &[(Venue::Uni, Venue::Aero)][..],
                Self::Usds => &[(Venue::Psm, Venue::Aero), (Venue::Psm, Venue::Uni)][..],
            } {
                for (buy, sell) in [(*one, *two), (*two, *one)] {
                    out.push(Route {
                        market: self,
                        buy,
                        sell,
                        input: size as u128 * 1_000_000,
                    });
                }
            }
        }
        out
    }
}
impl Route {
    pub fn quote(self, first: bool, amount: u128) -> Result<Call3> {
        let asset = encode_address_word(&parse_address(self.market.token())?);
        let cash = encode_address_word(&parse_address(USDC)?);
        let (a, b) = if first { (cash, asset) } else { (asset, cash) };
        let value = encode_u256_u128(amount);
        match if first { self.buy } else { self.sell } {
            Venue::Uni => call(
                UNI,
                "quoteExactInputSingle((address,address,uint256,uint24,uint160))",
                &[a, b, value, encode_u256_u128(500), [0; 32]],
            ),
            // int24 tick spacing, NOT a fixed fee. Slipstream determines its fee at the target block.
            Venue::Aero => call(
                AERO,
                "quoteExactInputSingle((address,address,uint256,int24,uint160))",
                &[
                    a,
                    b,
                    value,
                    encode_u256_u128(if self.market == Market::Btc { 100 } else { 1 }),
                    [0; 32],
                ],
            ),
            Venue::Psm => call(
                PSM,
                "previewSwapExactIn(address,address,uint256)",
                &[a, b, value],
            ),
        }
    }
}

pub fn psm_reserves() -> Result<Vec<Call3>> {
    let holder = encode_address_word(&parse_address(PSM)?);
    Ok(vec![
        call(PSM, "pocket()", &[])?,
        call(USDC, "balanceOf(address)", &[holder])?,
        call(USDS, "balanceOf(address)", &[holder])?,
    ])
}
pub fn check_liquidity(
    route: Route,
    first: u128,
    last: u128,
    reserves: &[Call3Result],
) -> Result<()> {
    if route.market == Market::Usds {
        ensure!(
            reserves.len() == 3
                && reserves[0].success
                && reserves[0].return_data == encode_address_word(&parse_address(PSM)?),
            "unknown PSM pocket"
        );
        let (idx, need) = if route.buy == Venue::Psm {
            (2, first)
        } else {
            (1, last)
        };
        ensure!(
            number(&reserves[idx])? >= need,
            "insufficient PSM inventory"
        );
    }
    Ok(())
}

/// ERC-4626 previews ignore owner limits. Keep them outside candidate ranking.
pub async fn preview_vault(
    rpc: &crate::Reader,
    vault: &str,
    owner: Option<&str>,
    sizes: &[u64],
    block: u64,
) -> Result<serde_json::Value> {
    let header = rpc.header(block).await?;
    let hash = &header["hash"];
    let mut calls = vec![call(vault, "asset()", &[])?];
    for n in sizes {
        calls.push(call(
            vault,
            "previewDeposit(uint256)",
            &[encode_u256_u128(*n as u128 * 1_000_000)],
        )?);
    }
    if let Some(who) = owner {
        calls.push(call(
            vault,
            "maxRedeem(address)",
            &[encode_address_word(&parse_address(who)?)],
        )?);
    }
    let quotes = rpc.batch(block, hash, calls).await?;
    ensure!(
        quotes[0].success && quotes[0].return_data == encode_address_word(&parse_address(USDC)?),
        "vault does not report Base USDC as its underlying"
    );
    let limit = owner.map(|_| number(quotes.last().unwrap())).transpose()?;
    let shares = quotes[1..=sizes.len()]
        .iter()
        .map(number)
        .collect::<Result<Vec<_>>>()?;
    let redemptions = shares
        .iter()
        .map(|s| call(vault, "previewRedeem(uint256)", &[encode_u256_u128(*s)]))
        .collect::<Result<Vec<_>>>()?;
    let assets = rpc.batch(block, hash, redemptions).await?;
    let mut rows = Vec::new();
    for ((input, q), reply) in sizes.iter().zip(shares).zip(assets) {
        ensure!(q > 0, "zero shares");
        rows.push(serde_json::json!({"input_usdc":input,"shares_raw":q.to_string(),"preview_redeem_raw":number(&reply)?.to_string(),
            "within_current_owner_limit":limit.map(|max|q<=max)}));
    }
    Ok(
        serde_json::json!({"mode":"vault_preview_only","block":block,"block_hash":hash,"vault":vault,"rows":rows}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    fn word(n: u128) -> Call3Result {
        Call3Result {
            success: true,
            return_data: encode_u256_u128(n).to_vec(),
        }
    }
    #[test]
    fn different_quote_abis_and_directions() {
        let r = Market::Btc.routes(&[500])[0];
        let buy = r.quote(true, r.input).unwrap();
        let sell = r.quote(false, 959117).unwrap();
        assert_eq!(hex::encode(&buy.call_data[..4]), "c6a5026a");
        assert_eq!(hex::encode(&sell.call_data[..4]), "9e7defe6");
        assert_eq!(read_u128_word(&buy.call_data, 68).unwrap(), 500_000_000);
        assert_eq!(read_u128_word(&sell.call_data, 100).unwrap(), 100);
        assert_eq!(&buy.call_data[4..36], &sell.call_data[36..68]);
        assert_eq!(&buy.call_data[36..68], &sell.call_data[4..36]);
        let p = Market::Usds.routes(&[500])[0];
        assert_eq!(
            hex::encode(&p.quote(true, p.input).unwrap().call_data[..4]),
            "00d8088a"
        );
        assert_eq!(
            read_u128_word(&p.quote(false, 1).unwrap().call_data, 100).unwrap(),
            1
        );
    }
    #[test]
    fn psm_must_have_output_inventory_in_correct_units() {
        let routes = Market::Usds.routes(&[500]);
        let mut inv = [
            Call3Result {
                success: true,
                return_data: encode_address_word(&parse_address(PSM).unwrap()).to_vec(),
            },
            word(500_000_000),
            word(500 * 10u128.pow(18)),
        ];
        assert!(check_liquidity(routes[0], 500 * 10u128.pow(18), 0, &inv).is_ok());
        assert!(check_liquidity(routes[0], 501 * 10u128.pow(18), 0, &inv).is_err());
        assert!(check_liquidity(routes[1], 0, 500_000_001, &inv).is_err());
        inv[0] = word(0);
        assert!(check_liquidity(routes[1], 0, 1, &inv).is_err());
    }
    #[test]
    fn failed_or_truncated_or_oversized_quote_is_rejected() {
        let mut r = word(5);
        r.success = false;
        assert!(number(&r).is_err());
        r.success = true;
        r.return_data[0] = 1;
        assert!(number(&r).is_err());
        r.return_data.pop();
        assert!(number(&r).is_err());
    }
}
