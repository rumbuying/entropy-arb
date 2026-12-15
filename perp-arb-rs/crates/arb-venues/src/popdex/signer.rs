use anyhow::{anyhow, Result};
use k256::ecdsa::{RecoveryId, Signature, SigningKey, VerifyingKey};
use serde_json::Value;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use tiny_keccak::{Hasher, Keccak};

pub const POPDEX_MAINNET_CHAIN_ID: u64 = 2184;
pub const POPDEX_TESTNET_CHAIN_ID: u64 = 34952;

/// Core precompile addresses (Morph Tachyon / PopDEX).
pub const ORDER_CONTRACT: [u8; 20] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10, 0x00,
];
pub const ACCOUNT_CONTRACT: [u8; 20] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10, 0x08,
];
pub const USER_CONFIG_CONTRACT: [u8; 20] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10, 0x09,
];
pub const ZERO_ADDRESS: [u8; 20] = [0u8; 20];

/// Safe Legacy gas limit for Core precompile calls (chain is gasless: gasPrice = 0, gasUsed = 0).
pub const DEFAULT_PRECOMPILE_GAS_LIMIT: u64 = 100_000;
/// Recommended EIP-712 (0x7f) gas limit per official PopDEX docs.
pub const EIP712_GAS_LIMIT: u64 = 21_000;

/// OrderParams byte values (PopDEX Order precompile spec).
pub const CAT_FUTURES: u8 = 2;
pub const ORDER_TYPE_LIMIT: u8 = 0;
pub const ORDER_TYPE_MARKET: u8 = 1;
pub const SIDE_BUY: u8 = 0;
pub const SIDE_SELL: u8 = 1;
pub const TIF_GTC: u8 = 1;
pub const TIF_IOC: u8 = 2;
pub const TIF_FOK: u8 = 3;
pub const TIF_POST_ONLY: u8 = 4;

/// Nonce parity policy so `arb-bot` (Even) and `vol-bot` (Odd) NEVER collide even when sharing one Agent Key.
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
    pub price_18: u128,
    pub qty_18: u128,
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

/// Convert a positive decimal string (e.g. "73627", "0.0002", "60000.50") to exact 18-decimal integer.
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
    if int_part.is_empty() && frac_part.is_empty() {
        return Err(anyhow!("empty decimal string '{raw}'"));
    }
    let frac_trimmed = frac_part.trim_end_matches('0');
    if frac_trimmed.len() > 18 {
        return Err(anyhow!(
            "decimal '{raw}' has >18 fractional digits ({})",
            frac_trimmed.len()
        ));
    }
    let mut val: u128 = 0;
    for ch in int_part.chars() {
        let d = ch
            .to_digit(10)
            .ok_or_else(|| anyhow!("invalid digit '{ch}' in '{raw}'"))? as u128;
        val = val
            .checked_mul(10)
            .and_then(|v| v.checked_add(d))
            .ok_or_else(|| anyhow!("fixed18 overflow for '{raw}'"))?;
    }
    for ch in frac_trimmed.chars() {
        let d = ch
            .to_digit(10)
            .ok_or_else(|| anyhow!("invalid digit '{ch}' in '{raw}'"))? as u128;
        val = val
            .checked_mul(10)
            .and_then(|v| v.checked_add(d))
            .ok_or_else(|| anyhow!("fixed18 overflow for '{raw}'"))?;
    }
    let pad_zeros = 18 - frac_trimmed.len();
    for _ in 0..pad_zeros {
        val = val
            .checked_mul(10)
            .ok_or_else(|| anyhow!("fixed18 overflow scaling '{raw}'"))?;
    }
    Ok(val)
}

/// Convert a floating-point value onto an exact integer multiple of `step_18` (guaranteed `val_18 % step_18 == 0`).
/// Returns `(exact_fixed18, snapped_f64)`.
pub fn snap_to_step_fixed18(val: f64, step_18: u128, round_up: bool) -> Result<(u128, f64)> {
    if !val.is_finite() || val < 0.0 {
        return Err(anyhow!("invalid non-finite/negative value {val}"));
    }
    if step_18 == 0 {
        return Err(anyhow!("step_18 cannot be zero"));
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
    let snapped_f64 = (exact_18 as f64) / 1e18;
    Ok((exact_18, snapped_f64))
}

/// Encode an ASCII client order ID (<= 32 bytes, allowed chars `0-9 a-z A-Z - + , _ #`) right-padded with zeros.
pub fn encode_bytes32_ascii(id: &str) -> Result<[u8; 32]> {
    let bytes = id.as_bytes();
    if bytes.len() > 32 {
        return Err(anyhow!(
            "bytes32 ASCII string exceeds 32 bytes ({}): '{}'",
            bytes.len(),
            id
        ));
    }
    let mut out = [0u8; 32];
    out[..bytes.len()].copy_from_slice(bytes);
    Ok(out)
}

/// Sanitize arbitrary client order ID to valid PopDEX on-chain charset (`0-9 a-z A-Z -`, max 32 bytes).
/// Note: PopDEX Order precompile rejects `'_'` on-chain, so map any other char to `'-'`.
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

pub fn decode_bytes32_ascii(word: &[u8]) -> String {
    let end = word
        .iter()
        .rposition(|&b| b != 0)
        .map(|i| i + 1)
        .unwrap_or(0);
    String::from_utf8_lossy(&word[..end]).to_string()
}

/// Pack PopDEX `orderParams` (`bytes32`, byte 0 = leftmost).
/// Always sets Futures (`2`), BaseToken (`0`), Cross margin (`0`), Oneway positionSide (`0`), STP None (`0`).
pub fn pack_order_params(order_type: u8, side: u8, tif: u8, reduce_only: bool) -> [u8; 32] {
    let mut p = [0u8; 32];
    p[0] = CAT_FUTURES;
    p[1] = order_type;
    p[2] = side;
    p[3] = tif;
    p[4] = 0; // BaseToken
    p[5] = 0; // bbo = None
    p[6] = if reduce_only { 1 } else { 0 };
    p[7] = 0; // positionSide = None (Oneway mode)
    p[8] = 0; // marginMode = Cross
    p[9] = 0; // stpMode = None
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
fn push_abi_u64(buf: &mut Vec<u8>, v: u64) {
    buf.extend_from_slice(&[0u8; 24]);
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

#[inline]
fn push_abi_bool(buf: &mut Vec<u8>, v: bool) {
    push_abi_u8(buf, if v { 1 } else { 0 });
}

/// `placeOrder(address,bytes32,uint16,bytes32,uint256,uint256,uint256,address,uint256)` -> `0x0f05a9d9`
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

/// `cancelOrder(address,uint128,bytes32)` -> `0xdbc3cd0a`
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

/// `cancelAllOrders(address,uint16,(bool,uint8),(bool,uint8),(bool,bool))`
/// Passing `symbol_id = 0` cancels across all symbols; `category = Some(CAT_FUTURES)` restricts to Futures.
pub fn encode_cancel_all_orders(
    account: &[u8; 20],
    symbol_id: u16,
    category: Option<u8>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 8 * 32);
    out.extend_from_slice(&fn_selector(
        "cancelAllOrders(address,uint16,(bool,uint8),(bool,uint8),(bool,bool))",
    ));
    push_abi_address(&mut out, account);
    push_abi_u16(&mut out, symbol_id);
    // OptionalCategory { bool isSome, uint8 value }
    push_abi_bool(&mut out, category.is_some());
    push_abi_u8(&mut out, category.unwrap_or(0));
    // OptionalOrderCategory { isSome: false, value: 0 }
    push_abi_bool(&mut out, false);
    push_abi_u8(&mut out, 0);
    // OptionalBool { isSome: false, value: false }
    push_abi_bool(&mut out, false);
    push_abi_bool(&mut out, false);
    out
}

/// `UserConfig.updateLeverage(address,(uint8,uint16,address,uint8))`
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

/// `Account.approveAgent(address,address,bytes32,uint64,uint64,bool)`
pub fn encode_approve_agent(
    agent: &[u8; 20],
    delegator: &[u8; 20],
    name_bytes32: &[u8; 32],
    expires_at_ms: u64,
    initial_nonce: u64,
    is_global: bool,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 6 * 32);
    out.extend_from_slice(&fn_selector(
        "approveAgent(address,address,bytes32,uint64,uint64,bool)",
    ));
    push_abi_address(&mut out, agent);
    push_abi_address(&mut out, delegator);
    out.extend_from_slice(name_bytes32);
    push_abi_u64(&mut out, expires_at_ms);
    push_abi_u64(&mut out, initial_nonce);
    push_abi_bool(&mut out, is_global);
    out
}

/// `Account.replaceAgent(address,address,uint64,uint64)`
pub fn encode_replace_agent(
    old_agent: &[u8; 20],
    new_agent: &[u8; 20],
    expires_at_ms: u64,
    initial_nonce: u64,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 4 * 32);
    out.extend_from_slice(&fn_selector(
        "replaceAgent(address,address,uint64,uint64)",
    ));
    push_abi_address(&mut out, old_agent);
    push_abi_address(&mut out, new_agent);
    push_abi_u64(&mut out, expires_at_ms);
    push_abi_u64(&mut out, initial_nonce);
    out
}

/// `Account.revokeAgent(address)`
pub fn encode_revoke_agent(agent: &[u8; 20]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 32);
    out.extend_from_slice(&fn_selector("revokeAgent(address)"));
    push_abi_address(&mut out, agent);
    out
}

// ==================== Minimal Canonical RLP Encoder ====================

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

pub fn rlp_bytes(bytes: &[u8]) -> Vec<u8> {
    if bytes.len() == 1 && bytes[0] < 0x80 {
        vec![bytes[0]]
    } else {
        let mut out = rlp_length_prefix(bytes.len(), 0x80);
        out.extend_from_slice(bytes);
        out
    }
}

pub fn rlp_u64(v: u64) -> Vec<u8> {
    if v == 0 {
        vec![0x80]
    } else {
        let be = v.to_be_bytes();
        let first_nz = be.iter().position(|&b| b != 0).unwrap_or(be.len());
        rlp_bytes(&be[first_nz..])
    }
}

pub fn rlp_big_be_trimmed(bytes: &[u8]) -> Vec<u8> {
    let first_nz = bytes.iter().position(|&b| b != 0);
    match first_nz {
        None => vec![0x80],
        Some(idx) => rlp_bytes(&bytes[idx..]),
    }
}

pub fn rlp_list(encoded_items: &[Vec<u8>]) -> Vec<u8> {
    let total_len: usize = encoded_items.iter().map(|i| i.len()).sum();
    let mut out = rlp_length_prefix(total_len, 0xc0);
    for item in encoded_items {
        out.extend_from_slice(item);
    }
    out
}

// ==================== Receipt Event Decoders ====================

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
        let data_hex = lg.get("data").and_then(|v| v.as_str()).unwrap_or("");
        let data = hex_to_bytes(data_hex)?;
        if data.len() < 8 * 32 {
            continue;
        }
        let order_id = u128_from_word(&data[0..32]);
        let client_oid = decode_bytes32_ascii(&data[32..64]);
        let price_18 = u128_from_word(&data[64..96]);
        let qty_18 = u128_from_word(&data[96..128]);
        // word 4 is borrowAmount
        let status = data[160 + 31];
        let succeeded = data[192 + 31] != 0;
        let code = u32_from_word(&data[224..256]);
        return Some(OrderCreateEvent {
            order_id,
            client_oid,
            price_18,
            qty_18,
            status,
            succeeded,
            code,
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
        let data_hex = lg.get("data").and_then(|v| v.as_str()).unwrap_or("");
        let data = hex_to_bytes(data_hex)?;
        if data.len() < 4 * 32 {
            continue;
        }
        let order_id = u128_from_word(&data[0..32]);
        let client_oid = decode_bytes32_ascii(&data[32..64]);
        let succeeded = data[64 + 31] != 0;
        let code = u32_from_word(&data[96..128]);
        return Some(OrderCancelEvent {
            order_id,
            client_oid,
            succeeded,
            code,
        });
    }
    None
}

// ==================== EIP-712 Helpers (0x7f tx for Main Wallet / Agent Approval) ====================

pub fn eip712_domain_separator(signature_chain_id: u64) -> [u8; 32] {
    let domain_typehash = keccak256(
        b"EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)",
    );
    let name_hash = keccak256(b"PopDEX User Transaction");
    let version_hash = keccak256(b"1");
    let mut enc = Vec::with_capacity(5 * 32);
    enc.extend_from_slice(&domain_typehash);
    enc.extend_from_slice(&name_hash);
    enc.extend_from_slice(&version_hash);
    push_abi_u64(&mut enc, signature_chain_id);
    push_abi_address(&mut enc, &ZERO_ADDRESS);
    keccak256(&enc)
}

pub fn eip712_user_action_signing_hash(
    target_chain_id: u64,
    signature_chain_id: u64,
    nonce: u64,
    gas_limit: u64,
    to: &[u8; 20],
    data: &[u8],
) -> [u8; 32] {
    let domain_sep = eip712_domain_separator(signature_chain_id);
    let action_typehash = keccak256(
        b"UserAction(uint64 targetChainId,address to,uint64 nonce,uint64 gasLimit,bytes data)",
    );
    let data_hash = keccak256(data);
    let mut struct_enc = Vec::with_capacity(6 * 32);
    struct_enc.extend_from_slice(&action_typehash);
    push_abi_u64(&mut struct_enc, target_chain_id);
    push_abi_address(&mut struct_enc, to);
    push_abi_u64(&mut struct_enc, nonce);
    push_abi_u64(&mut struct_enc, gas_limit);
    struct_enc.extend_from_slice(&data_hash);
    let struct_hash = keccak256(&struct_enc);

    let mut preimage = Vec::with_capacity(2 + 64);
    preimage.push(0x19);
    preimage.push(0x01);
    preimage.extend_from_slice(&domain_sep);
    preimage.extend_from_slice(&struct_hash);
    keccak256(&preimage)
}

pub fn encode_eip712_raw_tx(
    target_chain_id: u64,
    signature_chain_id: u64,
    nonce: u64,
    gas_limit: u64,
    to: &[u8; 20],
    data: &[u8],
    y_parity: u8,
    r: &[u8; 32],
    s: &[u8; 32],
) -> (Vec<u8>, [u8; 32]) {
    let rlp = rlp_list(&[
        rlp_u64(target_chain_id),
        rlp_u64(signature_chain_id),
        rlp_u64(nonce),
        rlp_u64(gas_limit),
        rlp_bytes(to),
        rlp_bytes(data),
        rlp_u64(y_parity as u64),
        rlp_big_be_trimmed(r),
        rlp_big_be_trimmed(s),
    ]);
    let mut raw = Vec::with_capacity(1 + rlp.len());
    raw.push(0x7f);
    raw.extend_from_slice(&rlp);
    let tx_hash = keccak256(&raw);
    (raw, tx_hash)
}

// ==================== PopDexSigner ====================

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
            return Err(anyhow!(
                "PopDEX private key must be 32 bytes, got {}",
                bytes.len()
            ));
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

    /// Generate a fresh secp256k1 keypair using OS CSPRNG (`/dev/urandom`). Returns `(privkey_0x_hex, address_0x_hex)`.
    pub fn generate_fresh_keypair() -> Result<(String, String)> {
        use std::io::Read;
        let mut f = std::fs::File::open("/dev/urandom")
            .map_err(|e| anyhow!("failed opening /dev/urandom: {e}"))?;
        let mut buf = [0u8; 32];
        for _ in 0..8 {
            f.read_exact(&mut buf)?;
            if let Ok(sk) = SigningKey::from_slice(&buf) {
                let addr = address_from_verifying_key(sk.verifying_key());
                return Ok((format!("0x{}", hex::encode(buf)), format_eth_address(&addr)));
            }
        }
        Err(anyhow!("failed generating valid secp256k1 keypair"))
    }

    pub fn main_address_hex(&self) -> String {
        format_eth_address(&self.main_address)
    }

    pub fn signer_address_hex(&self) -> String {
        format_eth_address(&self.signer_address)
    }

    /// Generate a strictly monotonic millisecond timestamp nonce honoring `self.parity` (`Even` or `Odd`).
    /// Guarantees zero collisions between `arb-bot` (Even) and `vol-bot` (Odd) even on a shared Agent Key!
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

    /// Sign a prehash digest and return `(y_parity, r, s)` with canonical low-s.
    fn sign_digest(&self, digest: &[u8; 32]) -> Result<(u8, [u8; 32], [u8; 32])> {
        let (sig, rec_id): (Signature, RecoveryId) = self
            .signing_key
            .sign_prehash_recoverable(digest)
            .map_err(|e| anyhow!("secp256k1 sign failed: {e}"))?;
        let sig_bytes = sig.to_bytes();
        let mut r = [0u8; 32];
        let mut s = [0u8; 32];
        r.copy_from_slice(&sig_bytes[0..32]);
        s.copy_from_slice(&sig_bytes[32..64]);
        let y_parity = if rec_id.is_y_odd() { 1 } else { 0 };
        Ok((y_parity, r, s))
    }

    /// Sign a standard Legacy (type 0) EIP-155 Ethereum transaction for Agent Key execution.
    /// Returns `(raw_tx_bytes, tx_hash)`.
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
            rlp_u64(0), // value = 0
            rlp_bytes(data),
            rlp_u64(self.chain_id),
            rlp_u64(0),
            rlp_u64(0),
        ]);
        let digest = keccak256(&unsigned);
        let (y_parity, r, s) = self.sign_digest(&digest)?;
        let v = (y_parity as u64) + 35 + 2 * self.chain_id;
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

    /// Sign a PopDEX EIP-712 (type `0x7f`) transaction (recommended for main-wallet calls like `approveAgent`).
    pub fn sign_eip712_tx(
        &self,
        signature_chain_id: u64,
        nonce: u64,
        to: &[u8; 20],
        data: &[u8],
    ) -> Result<(Vec<u8>, [u8; 32])> {
        let digest = eip712_user_action_signing_hash(
            self.chain_id,
            signature_chain_id,
            nonce,
            EIP712_GAS_LIMIT,
            to,
            data,
        );
        let (y_parity, r, s) = self.sign_digest(&digest)?;
        Ok(encode_eip712_raw_tx(
            self.chain_id,
            signature_chain_id,
            nonce,
            EIP712_GAS_LIMIT,
            to,
            data,
            y_parity,
            &r,
            &s,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn official_order_params_and_place_order_worked_example() {
        // Official PopDEX vector 1: Futures / Limit / Buy / GTC / BaseToken
        let params = pack_order_params(ORDER_TYPE_LIMIT, SIDE_BUY, TIF_GTC, false);
        let expected_params =
            "0200000100000000000000000000000000000000000000000000000000000000";
        assert_eq!(hex::encode(params), expected_params);

        // Official PopDEX EIP-712 worked example (Send-Transaction.md)
        let acct = parse_eth_address("0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266").unwrap();
        let cloid = encode_bytes32_ascii("doc-eip712-1").unwrap();
        let price_18 = fixed18_from_decimal_str("73627").unwrap();
        let qty_18 = fixed18_from_decimal_str("0.0002").unwrap();
        let data = encode_place_order(
            &acct,
            &cloid,
            20000,
            &params,
            price_18,
            qty_18,
            0,
            &ZERO_ADDRESS,
            0,
        );
        let expected_data = concat!(
            "0f05a9d9",
            "000000000000000000000000f39fd6e51aad88f6f4ce6ab8827279cfffb92266",
            "646f632d6569703731322d310000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000004e20",
            "0200000100000000000000000000000000000000000000000000000000000000",
            "000000000000000000000000000000000000000000000f9753e2076f758c0000",
            "0000000000000000000000000000000000000000000000000000b5e620f48000",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "0000000000000000000000000000000000000000000000000000000000000000",
        );
        assert_eq!(hex::encode(&data), expected_data);

        // Verify official EIP-712 domainSeparator, signingHash, raw 0x7f encoding, and txHash!
        let dom = eip712_domain_separator(1);
        assert_eq!(
            hex::encode(dom),
            "d15969c56bf704da88c3658157020790747ffe63675ca0ed93ab2034cbea96ef"
        );
        let sh = eip712_user_action_signing_hash(34952, 1, 0, 21000, &ORDER_CONTRACT, &data);
        assert_eq!(
            hex::encode(sh),
            "2155a3ea366ed65fed757a86dfba97b2f74e6210dc59cb9c5f8e5ceacb5e93ef"
        );
        let sig_bytes = hex::decode(
            "0480d6596ce4fc150d0b0fc77b95bdc47abad9bd544c68f6719b4b683dd55f8f2f8b43c930cd0b74812b4384713d84d10aa07ee52962678dcd6b21154ceb8fa81c",
        )
        .unwrap();
        let mut r = [0u8; 32];
        let mut s = [0u8; 32];
        r.copy_from_slice(&sig_bytes[0..32]);
        s.copy_from_slice(&sig_bytes[32..64]);
        let y_parity = sig_bytes[64] - 27;
        let (raw, tx_hash) =
            encode_eip712_raw_tx(34952, 1, 0, 21000, &ORDER_CONTRACT, &data, y_parity, &r, &s);
        assert_eq!(raw.len(), 395);
        assert_eq!(
            hex::encode(tx_hash),
            "06d69b104c3caa9607baa0e347463e56b53127f94413ceb980a57476a6230336"
        );
    }

    #[test]
    fn real_mainnet_event_topics_and_log_decoders() {
        // Exact topics observed in PopDEX mainnet block 0x7111d94
        assert_eq!(
            hex::encode(order_create_topic()),
            "c46df48439e3f32aac44d42c8a73fa7bc06d9b598e1dbe7f11c264c6bf80eae1"
        );
        assert_eq!(
            hex::encode(order_cancel_topic()),
            "2ac4023c2d7359074e9f4928d52ef3ba6ed98202e7a8790ac648822d6c790332"
        );
        // Cancel selector observed on mainnet: 0xdbc3cd0a
        assert_eq!(
            hex::encode(fn_selector("cancelOrder(address,uint128,bytes32)")),
            "dbc3cd0a"
        );

        // Decode synthetic OrderCreate log matching exact 8-word mainnet layout
        let mut data = Vec::new();
        push_abi_u128(&mut data, 1018440284086403072u128);
        data.extend_from_slice(&encode_bytes32_ascii("arb-pop-123").unwrap());
        push_abi_u128(&mut data, fixed18_from_decimal_str("100.5").unwrap());
        push_abi_u128(&mut data, fixed18_from_decimal_str("2.5").unwrap());
        push_abi_u128(&mut data, 0);
        push_abi_u8(&mut data, 5); // FullyFilled
        push_abi_bool(&mut data, true);
        push_abi_u64(&mut data, 0);
        let logs = vec![json!({
            "address": "0x0000000000000000000000000000000000001000",
            "topics": [
                format!("0x{}", hex::encode(order_create_topic())),
                "0x0000000000000000000000001111111111111111111111111111111111111111",
                "0x0000000000000000000000000000000000000000000000000000000000004e20"
            ],
            "data": format!("0x{}", hex::encode(&data))
        })];
        let ev = decode_order_create_logs(&logs).expect("decode OrderCreate");
        assert_eq!(ev.order_id, 1018440284086403072u128);
        assert_eq!(ev.client_oid, "arb-pop-123");
        assert_eq!(ev.status, 5);
        assert!(ev.succeeded);
        assert_eq!(ev.code, 0);

        // Real mainnet OrderCancel log from block 0x7111d94
        let cancel_logs = vec![json!({
            "address": "0x0000000000000000000000000000000000001000",
            "topics": [
                "0x2ac4023c2d7359074e9f4928d52ef3ba6ed98202e7a8790ac648822d6c790332",
                "0x000000000000000000000000fffffffffffffffffffffffffffffffffffffffa"
            ],
            "data": "0x0000000000000000000000000000000000000000000000000e2239e3b1c0002d4d522d313536343237303735383537373533343437320000000000000000000000000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000000"
        })];
        let cev = decode_order_cancel_logs(&cancel_logs).expect("decode OrderCancel");
        assert_eq!(cev.order_id, 0x0e2239e3b1c0002du128);
        assert_eq!(cev.client_oid, "MR-1564270758577534472");
        assert!(cev.succeeded);
        assert_eq!(cev.code, 0);
    }

    #[test]
    fn legacy_eip155_signing_and_parity_disjoint_nonces() {
        // Hardhat well-known test key #0
        let pk = "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
        let arb_signer =
            PopDexSigner::from_hex(pk, None, POPDEX_MAINNET_CHAIN_ID, NonceParity::Even).unwrap();
        let vol_signer =
            PopDexSigner::from_hex(pk, None, POPDEX_MAINNET_CHAIN_ID, NonceParity::Odd).unwrap();
        assert_eq!(
            arb_signer.signer_address_hex(),
            "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
        );

        // Even vs Odd nonces at identical timestamps are 100% disjoint!
        let mut arb_nonces = Vec::new();
        let mut vol_nonces = Vec::new();
        for _ in 0..10 {
            let a = arb_signer.next_agent_nonce_at(1_797_305_000_000);
            let v = vol_signer.next_agent_nonce_at(1_797_305_000_000);
            assert_eq!(a % 2, 0);
            assert_eq!(v % 2, 1);
            arb_nonces.push(a);
            vol_nonces.push(v);
        }
        for a in &arb_nonces {
            assert!(!vol_nonces.contains(a));
        }

        // Legacy EIP-155 tx encodes cleanly and produces valid RLP list header
        let data = encode_cancel_order(&arb_signer.main_address, 42, &[0u8; 32]);
        let (raw, tx_hash) = arb_signer
            .sign_legacy_tx(arb_nonces[0], 0, DEFAULT_PRECOMPILE_GAS_LIMIT, &ORDER_CONTRACT, &data)
            .unwrap();
        assert!(raw.len() > 120);
        assert!(raw[0] >= 0xf8); // RLP long list prefix
        assert_eq!(keccak256(&raw), tx_hash);
    }

    #[test]
    fn exact_step_snapping_never_violates_modulo() {
        let tick_18 = fixed18_from_decimal_str("0.00025").unwrap();
        let (p_dn, _) = snap_to_step_fixed18(1.234567, tick_18, false).unwrap();
        let (p_up, _) = snap_to_step_fixed18(1.234567, tick_18, true).unwrap();
        assert_eq!(p_dn % tick_18, 0);
        assert_eq!(p_up % tick_18, 0);
        assert_eq!(p_up - p_dn, tick_18);
    }
}
