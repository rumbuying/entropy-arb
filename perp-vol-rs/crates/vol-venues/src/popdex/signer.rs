use anyhow::{anyhow, Result};
use k256::ecdsa::{RecoveryId, Signature, SigningKey, VerifyingKey};
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tiny_keccak::{Hasher, Keccak};

pub const POPDEX_MAINNET_CHAIN_ID: u64 = 2184;
pub const POPDEX_TESTNET_CHAIN_ID: u64 = 34952;

pub const ORDER_CONTRACT: [u8; 20] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10, 0x00,
];
pub const USER_CONFIG_CONTRACT: [u8; 20] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10, 0x09,
];
pub const ZERO_ADDRESS: [u8; 20] = [0u8; 20];
pub const DEFAULT_PRECOMPILE_GAS_LIMIT: u64 = 100_000;

pub const CAT_FUTURES: u8 = 2;
pub const ORDER_TYPE_LIMIT: u8 = 0;
pub const SIDE_BUY: u8 = 0;
pub const SIDE_SELL: u8 = 1;
pub const TIF_GTC: u8 = 1;
pub const TIF_IOC: u8 = 2;
pub const TIF_POST_ONLY: u8 = 4;

/// Nonce parity policy: `perp-arb-rs` uses Even, `perp-vol-rs` uses Odd -> zero collision even on shared Agent Key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NonceParity {
    Any,
    Even,
    Odd,
}

#[derive(Debug, Clone)]
pub struct OrderCreateEvent {
    pub order_id: u128,
    pub client_oid: String,
    pub status: u8,
    pub succeeded: bool,
    pub code: u32,
}

#[derive(Debug, Clone)]
pub struct OrderCancelEvent {
    pub order_id: u128,
    pub client_oid: String,
    pub succeeded: bool,
    pub code: u32,
}

#[inline]
pub fn keccak256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Keccak::v256();
    hasher.update(data);
    let mut out = [0u8; 32];
    hasher.finalize(&mut out);
    out
}

#[inline]
pub fn fn_selector(signature: &str) -> [u8; 4] {
    let h = keccak256(signature.as_bytes());
    [h[0], h[1], h[2], h[3]]
}

pub fn parse_eth_address(addr: &str) -> Result<[u8; 20]> {
    let clean = addr.trim().trim_start_matches("0x").trim_start_matches("0X");
    if clean.len() != 40 {
        return Err(anyhow!("invalid EVM address length ({}): {}", clean.len(), addr));
    }
    let bytes = hex::decode(clean).map_err(|e| anyhow!("invalid EVM address hex: {e}"))?;
    let mut out = [0u8; 20];
    out.copy_from_slice(&bytes);
    Ok(out)
}

pub fn format_eth_address(addr: &[u8; 20]) -> String {
    format!("0x{}", hex::encode(addr))
}

pub fn address_from_verifying_key(vk: &VerifyingKey) -> [u8; 20] {
    let uncompressed = vk.to_encoded_point(false);
    let hash = keccak256(&uncompressed.as_bytes()[1..]);
    let mut addr = [0u8; 20];
    addr.copy_from_slice(&hash[12..32]);
    addr
}

pub fn fixed18_from_decimal_str(raw: &str) -> Result<u128> {
    let s = raw.trim();
    if s.is_empty() || s.starts_with('-') {
        return Err(anyhow!("fixed18 expects non-negative decimal, got '{raw}'"));
    }
    let s = s.trim_start_matches('+');
    let (int_part, frac_part) = match s.split_once('.') {
        Some((i, f)) => (i, f),
        None => (s, ""),
    };
    let frac_trimmed = frac_part.trim_end_matches('0');
    if frac_trimmed.len() > 18 {
        return Err(anyhow!("decimal '{raw}' has >18 fractional digits"));
    }
    let mut val: u128 = 0;
    for ch in int_part.chars().chain(frac_trimmed.chars()) {
        let d = ch
            .to_digit(10)
            .ok_or_else(|| anyhow!("invalid digit '{ch}' in '{raw}'"))? as u128;
        val = val
            .checked_mul(10)
            .and_then(|v| v.checked_add(d))
            .ok_or_else(|| anyhow!("fixed18 overflow for '{raw}'"))?;
    }
    for _ in 0..(18 - frac_trimmed.len()) {
        val = val
            .checked_mul(10)
            .ok_or_else(|| anyhow!("fixed18 scale overflow for '{raw}'"))?;
    }
    Ok(val)
}

pub fn snap_to_step_fixed18(val: f64, step_18: u128, round_up: bool) -> Result<(u128, f64)> {
    if !val.is_finite() || val < 0.0 || step_18 == 0 {
        return Err(anyhow!("invalid value {val} or step {step_18}"));
    }
    let step_f = (step_18 as f64) / 1e18;
    let raw_steps = val / step_f;
    let steps = if round_up {
        (raw_steps - 1e-9).ceil().max(0.0) as u128
    } else {
        (raw_steps + 1e-9).floor().max(0.0) as u128
    };
    let exact_18 = steps
        .checked_mul(step_18)
        .ok_or_else(|| anyhow!("fixed18 step multiplication overflow"))?;
    Ok((exact_18, (exact_18 as f64) / 1e18))
}

pub fn sanitize_client_order_id(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(32));
    for ch in raw.chars() {
        if out.len() >= 32 {
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' {
            out.push(ch);
        } else {
            out.push('-');
        }
    }
    out
}

pub fn encode_bytes32_ascii(id: &str) -> Result<[u8; 32]> {
    let b = id.as_bytes();
    if b.len() > 32 {
        return Err(anyhow!("bytes32 string exceeds 32 bytes"));
    }
    let mut out = [0u8; 32];
    out[..b.len()].copy_from_slice(b);
    Ok(out)
}

pub fn decode_bytes32_ascii(word: &[u8]) -> String {
    let end = word
        .iter()
        .rposition(|&b| b != 0)
        .map(|i| i + 1)
        .unwrap_or(0);
    String::from_utf8_lossy(&word[..end]).to_string()
}

pub fn pack_order_params(order_type: u8, side: u8, tif: u8, reduce_only: bool) -> [u8; 32] {
    let mut p = [0u8; 32];
    p[0] = CAT_FUTURES;
    p[1] = order_type;
    p[2] = side;
    p[3] = tif;
    p[6] = if reduce_only { 1 } else { 0 };
    p
}

#[inline]
fn push_abi_address(buf: &mut Vec<u8>, addr: &[u8; 20]) {
    buf.extend_from_slice(&[0u8; 12]);
    buf.extend_from_slice(addr);
}

#[inline]
fn push_abi_u128(buf: &mut Vec<u8>, v: u128) {
    buf.extend_from_slice(&[0u8; 16]);
    buf.extend_from_slice(&v.to_be_bytes());
}

#[inline]
fn push_abi_u16(buf: &mut Vec<u8>, v: u16) {
    buf.extend_from_slice(&[0u8; 30]);
    buf.extend_from_slice(&v.to_be_bytes());
}

#[inline]
fn push_abi_u8(buf: &mut Vec<u8>, v: u8) {
    buf.extend_from_slice(&[0u8; 31]);
    buf.push(v);
}

#[allow(clippy::too_many_arguments)]
pub fn encode_place_order(
    account: &[u8; 20],
    client_order_id: &[u8; 32],
    symbol_id: u16,
    order_params: &[u8; 32],
    price_18: u128,
    qty_18: u128,
    slippage_18: u128,
    builder: &[u8; 20],
    builder_fee_rate_18: u128,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 9 * 32);
    out.extend_from_slice(&fn_selector(
        "placeOrder(address,bytes32,uint16,bytes32,uint256,uint256,uint256,address,uint256)",
    ));
    push_abi_address(&mut out, account);
    out.extend_from_slice(client_order_id);
    push_abi_u16(&mut out, symbol_id);
    out.extend_from_slice(order_params);
    push_abi_u128(&mut out, price_18);
    push_abi_u128(&mut out, qty_18);
    push_abi_u128(&mut out, slippage_18);
    push_abi_address(&mut out, builder);
    push_abi_u128(&mut out, builder_fee_rate_18);
    out
}

pub fn encode_cancel_order(
    account: &[u8; 20],
    order_id: u128,
    client_order_id: &[u8; 32],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 3 * 32);
    out.extend_from_slice(&fn_selector("cancelOrder(address,uint128,bytes32)"));
    push_abi_address(&mut out, account);
    push_abi_u128(&mut out, order_id);
    out.extend_from_slice(client_order_id);
    out
}

pub fn encode_update_leverage(account: &[u8; 20], new_leverage: u8, symbol_id: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 5 * 32);
    out.extend_from_slice(&fn_selector(
        "updateLeverage(address,(uint8,uint16,address,uint8))",
    ));
    push_abi_address(&mut out, account);
    push_abi_u8(&mut out, new_leverage);
    push_abi_u16(&mut out, symbol_id);
    push_abi_address(&mut out, &ZERO_ADDRESS);
    push_abi_u8(&mut out, CAT_FUTURES);
    out
}

// ==================== RLP ====================

fn rlp_length_prefix(len: usize, offset: u8) -> Vec<u8> {
    if len < 56 {
        vec![offset + len as u8]
    } else {
        let be = (len as u64).to_be_bytes();
        let first_nz = be.iter().position(|&b| b != 0).unwrap_or(be.len());
        let len_bytes = &be[first_nz..];
        let mut out = Vec::with_capacity(1 + len_bytes.len());
        out.push(offset + 55 + len_bytes.len() as u8);
        out.extend_from_slice(len_bytes);
        out
    }
}

fn rlp_bytes(bytes: &[u8]) -> Vec<u8> {
    if bytes.len() == 1 && bytes[0] < 0x80 {
        vec![bytes[0]]
    } else {
        let mut out = rlp_length_prefix(bytes.len(), 0x80);
        out.extend_from_slice(bytes);
        out
    }
}

fn rlp_u64(v: u64) -> Vec<u8> {
    if v == 0 {
        vec![0x80]
    } else {
        let be = v.to_be_bytes();
        let first_nz = be.iter().position(|&b| b != 0).unwrap_or(be.len());
        rlp_bytes(&be[first_nz..])
    }
}

fn rlp_big_be_trimmed(bytes: &[u8]) -> Vec<u8> {
    match bytes.iter().position(|&b| b != 0) {
        None => vec![0x80],
        Some(idx) => rlp_bytes(&bytes[idx..]),
    }
}

fn rlp_list(encoded_items: &[Vec<u8>]) -> Vec<u8> {
    let total_len: usize = encoded_items.iter().map(|i| i.len()).sum();
    let mut out = rlp_length_prefix(total_len, 0xc0);
    for item in encoded_items {
        out.extend_from_slice(item);
    }
    out
}

// ==================== Event Decoders ====================

pub fn order_create_topic() -> [u8; 32] {
    keccak256(
        b"OrderCreate(address,uint16,uint128,bytes32,int256,int256,int256,uint8,bool,uint32)",
    )
}

pub fn order_cancel_topic() -> [u8; 32] {
    keccak256(b"OrderCancel(address,uint128,bytes32,bool,uint32)")
}

fn hex_to_bytes(s: &str) -> Option<Vec<u8>> {
    hex::decode(s.trim().trim_start_matches("0x").trim_start_matches("0X")).ok()
}

fn u128_from_word(word: &[u8]) -> u128 {
    let mut arr = [0u8; 16];
    arr.copy_from_slice(&word[16..32]);
    u128::from_be_bytes(arr)
}

fn u32_from_word(word: &[u8]) -> u32 {
    let mut arr = [0u8; 4];
    arr.copy_from_slice(&word[28..32]);
    u32::from_be_bytes(arr)
}

pub fn decode_order_create_logs(logs: &[Value]) -> Option<OrderCreateEvent> {
    let expected = format!("0x{}", hex::encode(order_create_topic()));
    for lg in logs {
        let t0 = lg
            .get("topics")
            .and_then(|t| t.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !t0.eq_ignore_ascii_case(&expected) {
            continue;
        }
        let data = hex_to_bytes(lg.get("data").and_then(|v| v.as_str()).unwrap_or(""))?;
        if data.len() < 8 * 32 {
            continue;
        }
        return Some(OrderCreateEvent {
            order_id: u128_from_word(&data[0..32]),
            client_oid: decode_bytes32_ascii(&data[32..64]),
            status: data[160 + 31],
            succeeded: data[192 + 31] != 0,
            code: u32_from_word(&data[224..256]),
        });
    }
    None
}

pub fn decode_order_cancel_logs(logs: &[Value]) -> Option<OrderCancelEvent> {
    let expected = format!("0x{}", hex::encode(order_cancel_topic()));
    for lg in logs {
        let t0 = lg
            .get("topics")
            .and_then(|t| t.as_array())
            .and_then(|a| a.first())
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if !t0.eq_ignore_ascii_case(&expected) {
            continue;
        }
        let data = hex_to_bytes(lg.get("data").and_then(|v| v.as_str()).unwrap_or(""))?;
        if data.len() < 4 * 32 {
            continue;
        }
        return Some(OrderCancelEvent {
            order_id: u128_from_word(&data[0..32]),
            client_oid: decode_bytes32_ascii(&data[32..64]),
            succeeded: data[64 + 31] != 0,
            code: u32_from_word(&data[96..128]),
        });
    }
    None
}

// ==================== Signer ====================

pub struct PopDexSigner {
    signing_key: SigningKey,
    pub signer_address: [u8; 20],
    pub main_address: [u8; 20],
    pub chain_id: u64,
    pub parity: NonceParity,
    last_nonce: AtomicU64,
}

impl PopDexSigner {
    pub fn from_hex(
        private_key_hex: &str,
        main_address: Option<&str>,
        chain_id: u64,
        parity: NonceParity,
    ) -> Result<Self> {
        let clean = private_key_hex
            .trim()
            .trim_start_matches("0x")
            .trim_start_matches("0X");
        let bytes = hex::decode(clean).map_err(|e| anyhow!("invalid PopDEX private key hex: {e}"))?;
        if bytes.len() != 32 {
            return Err(anyhow!("PopDEX private key must be 32 bytes"));
        }
        let signing_key =
            SigningKey::from_slice(&bytes).map_err(|e| anyhow!("invalid secp256k1 key: {e}"))?;
        let signer_address = address_from_verifying_key(signing_key.verifying_key());
        let main_addr = match main_address {
            Some(s) if !s.trim().is_empty() => parse_eth_address(s)?,
            _ => signer_address,
        };
        Ok(Self {
            signing_key,
            signer_address,
            main_address: main_addr,
            chain_id,
            parity,
            last_nonce: AtomicU64::new(0),
        })
    }

    pub fn main_address_hex(&self) -> String {
        format_eth_address(&self.main_address)
    }

    pub fn next_agent_nonce(&self) -> u64 {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        self.next_agent_nonce_at(now_ms)
    }

    pub fn next_agent_nonce_at(&self, now_ms: u64) -> u64 {
        loop {
            let prev = self.last_nonce.load(Ordering::Relaxed);
            let mut candidate = now_ms.max(prev.saturating_add(1));
            match self.parity {
                NonceParity::Any => {}
                NonceParity::Even => {
                    if candidate % 2 != 0 {
                        candidate = candidate.saturating_add(1);
                    }
                }
                NonceParity::Odd => {
                    if candidate % 2 == 0 {
                        candidate = candidate.saturating_add(1);
                    }
                }
            }
            if self
                .last_nonce
                .compare_exchange(prev, candidate, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                return candidate;
            }
        }
    }

    pub fn sign_legacy_tx(
        &self,
        nonce: u64,
        gas_price: u64,
        gas_limit: u64,
        to: &[u8; 20],
        data: &[u8],
    ) -> Result<(Vec<u8>, [u8; 32])> {
        let unsigned = rlp_list(&[
            rlp_u64(nonce),
            rlp_u64(gas_price),
            rlp_u64(gas_limit),
            rlp_bytes(to),
            rlp_u64(0),
            rlp_bytes(data),
            rlp_u64(self.chain_id),
            rlp_u64(0),
            rlp_u64(0),
        ]);
        let digest = keccak256(&unsigned);
        let (sig, rec_id): (Signature, RecoveryId) = self
            .signing_key
            .sign_prehash_recoverable(&digest)
            .map_err(|e| anyhow!("secp256k1 sign failed: {e}"))?;
        let sig_bytes = sig.to_bytes();
        let mut r = [0u8; 32];
        let mut s = [0u8; 32];
        r.copy_from_slice(&sig_bytes[0..32]);
        s.copy_from_slice(&sig_bytes[32..64]);
        let y_parity = if rec_id.is_y_odd() { 1u64 } else { 0u64 };
        let v = y_parity + 35 + 2 * self.chain_id;
        let signed = rlp_list(&[
            rlp_u64(nonce),
            rlp_u64(gas_price),
            rlp_u64(gas_limit),
            rlp_bytes(to),
            rlp_u64(0),
            rlp_bytes(data),
            rlp_u64(v),
            rlp_big_be_trimmed(&r),
            rlp_big_be_trimmed(&s),
        ]);
        let tx_hash = keccak256(&signed);
        Ok((signed, tx_hash))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vol_odd_nonce_never_collides_with_arb_even() {
        let pk = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
        let odd = PopDexSigner::from_hex(pk, None, POPDEX_MAINNET_CHAIN_ID, NonceParity::Odd).unwrap();
        let even = PopDexSigner::from_hex(pk, None, POPDEX_MAINNET_CHAIN_ID, NonceParity::Even).unwrap();
        for _ in 0..8 {
            let o = odd.next_agent_nonce_at(1_797_305_000_000);
            let e = even.next_agent_nonce_at(1_797_305_000_000);
            assert_eq!(o % 2, 1);
            assert_eq!(e % 2, 0);
            assert_ne!(o, e);
        }
    }
}
