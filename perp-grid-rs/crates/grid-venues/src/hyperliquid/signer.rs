use anyhow::{anyhow, Result};
use k256::ecdsa::SigningKey;
use serde::Serialize;
use std::sync::atomic::{AtomicU64, Ordering};
use tiny_keccak::{Hasher, Keccak};

#[derive(Debug, Clone, Serialize)]
pub struct HlLimitTif {
    pub tif: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct HlTriggerSpec {
    #[serde(rename = "isMarket")]
    pub is_market: bool,
    #[serde(rename = "triggerPx")]
    pub trigger_px: String,
    pub tpsl: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum HlOrderTypeWire {
    Limit { limit: HlLimitTif },
    Trigger { trigger: HlTriggerSpec },
}

#[derive(Debug, Clone, Serialize)]
pub struct HlOrderWire {
    pub a: u32,
    pub b: bool,
    pub p: String,
    pub s: String,
    pub r: bool,
    pub t: HlOrderTypeWire,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub c: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HlOrderAction {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub orders: Vec<HlOrderWire>,
    pub grouping: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct HlCancelByCloidItem {
    pub asset: u32,
    pub cloid: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct HlCancelByCloidAction {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub cancels: Vec<HlCancelByCloidItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HlCancelItem {
    pub a: u32,
    pub o: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct HlCancelAction {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub cancels: Vec<HlCancelItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HlUpdateLeverageAction {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub asset: u32,
    #[serde(rename = "isCross")]
    pub is_cross: bool,
    pub leverage: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct HlSignature {
    pub r: String,
    pub s: String,
    pub v: u8,
}

#[derive(Debug, Clone, Serialize)]
pub struct HlSignedEnvelope<T: Serialize> {
    pub action: T,
    pub nonce: u64,
    pub signature: HlSignature,
    #[serde(rename = "vaultAddress")]
    pub vault_address: Option<String>,
    #[serde(rename = "expiresAfter", skip_serializing_if = "Option::is_none")]
    pub expires_after: Option<u64>,
}

pub struct HlSigner {
    signing_key: SigningKey,
    pub signer_address: String,
    pub query_address: String,
    pub is_mainnet: bool,
    nonce: AtomicU64,
}

impl HlSigner {
    pub fn from_hex(
        private_key_hex: &str,
        account_address: Option<&str>,
        is_mainnet: bool,
    ) -> Result<Self> {
        let clean = private_key_hex
            .trim()
            .trim_start_matches("0x")
            .trim_start_matches("0X");
        let bytes = hex::decode(clean).map_err(|e| anyhow!("invalid HL private key hex: {e}"))?;
        if bytes.len() != 32 {
            return Err(anyhow!(
                "HL private key must be 32 bytes, got {}",
                bytes.len()
            ));
        }
        let signing_key =
            SigningKey::from_slice(&bytes).map_err(|e| anyhow!("invalid secp256k1 key: {e}"))?;
        let uncompressed = signing_key.verifying_key().to_encoded_point(false);
        let pub_hash = keccak256(&uncompressed.as_bytes()[1..]);
        let signer_address = format!("0x{}", hex::encode(&pub_hash[12..]));
        let query_address = match account_address {
            Some(a) if !a.trim().is_empty() => a.trim().to_lowercase(),
            _ => signer_address.clone(),
        };
        let now_ms = grid_core::now_ms().max(1) as u64;
        Ok(Self {
            signing_key,
            signer_address,
            query_address,
            is_mainnet,
            nonce: AtomicU64::new(now_ms),
        })
    }

    pub fn next_nonce(&self) -> u64 {
        let now = grid_core::now_ms().max(1) as u64;
        loop {
            let cur = self.nonce.load(Ordering::Relaxed);
            let next = now.max(cur + 1);
            if self
                .nonce
                .compare_exchange_weak(cur, next, Ordering::SeqCst, Ordering::Relaxed)
                .is_ok()
            {
                return next;
            }
        }
    }

    pub fn action_hash<T: Serialize>(
        action: &T,
        vault_address: Option<&str>,
        nonce: u64,
        expires_after: Option<u64>,
    ) -> Result<[u8; 32]> {
        let mut data =
            rmp_serde::to_vec_named(action).map_err(|e| anyhow!("msgpack serialize failed: {e}"))?;
        data.extend_from_slice(&nonce.to_be_bytes());
        match vault_address {
            None => data.push(0x00),
            Some(addr) => {
                data.push(0x01);
                let clean = addr.trim().trim_start_matches("0x").trim_start_matches("0X");
                let ab = hex::decode(clean)?;
                if ab.len() != 20 {
                    return Err(anyhow!("invalid vault address length"));
                }
                data.extend_from_slice(&ab);
            }
        }
        if let Some(exp) = expires_after {
            data.push(0x00);
            data.extend_from_slice(&exp.to_be_bytes());
        }
        Ok(keccak256(&data))
    }

    pub fn sign_l1_action<T: Serialize>(
        &self,
        action: &T,
        vault_address: Option<&str>,
        nonce: u64,
        expires_after: Option<u64>,
    ) -> Result<HlSignature> {
        let conn_id = Self::action_hash(action, vault_address, nonce, expires_after)?;
        let digest = eip712_l1_digest(self.is_mainnet, &conn_id);
        let (sig, recid) = self
            .signing_key
            .sign_prehash_recoverable(&digest)
            .map_err(|e| anyhow!("ecdsa sign failed: {e}"))?;
        let sig_bytes = sig.to_bytes();
        Ok(HlSignature {
            r: format_scalar_hex(&sig_bytes[..32]),
            s: format_scalar_hex(&sig_bytes[32..64]),
            v: recid.to_byte() + 27,
        })
    }

    pub fn wrap_action<T: Serialize>(&self, action: T) -> Result<HlSignedEnvelope<T>> {
        let nonce = self.next_nonce();
        let signature = self.sign_l1_action(&action, None, nonce, None)?;
        Ok(HlSignedEnvelope {
            action,
            nonce,
            signature,
            vault_address: None,
            expires_after: None,
        })
    }
}

fn format_scalar_hex(bytes: &[u8]) -> String {
    let full = hex::encode(bytes);
    let trimmed = full.trim_start_matches('0');
    if trimmed.is_empty() {
        "0x0".to_string()
    } else {
        format!("0x{trimmed}")
    }
}

fn keccak256(data: &[u8]) -> [u8; 32] {
    let mut k = Keccak::v256();
    let mut out = [0u8; 32];
    k.update(data);
    k.finalize(&mut out);
    out
}

fn eip712_l1_digest(is_mainnet: bool, connection_id: &[u8; 32]) -> [u8; 32] {
    let domain_typehash = keccak256(
        b"EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)",
    );
    let name_hash = keccak256(b"Exchange");
    let version_hash = keccak256(b"1");
    let mut chain_id_word = [0u8; 32];
    chain_id_word[24..32].copy_from_slice(&1337u64.to_be_bytes());
    let verifying_contract_word = [0u8; 32];

    let mut dom_enc = Vec::with_capacity(32 * 5);
    dom_enc.extend_from_slice(&domain_typehash);
    dom_enc.extend_from_slice(&name_hash);
    dom_enc.extend_from_slice(&version_hash);
    dom_enc.extend_from_slice(&chain_id_word);
    dom_enc.extend_from_slice(&verifying_contract_word);
    let domain_separator = keccak256(&dom_enc);

    let agent_typehash = keccak256(b"Agent(string source,bytes32 connectionId)");
    let source_hash = keccak256(if is_mainnet { b"a" } else { b"b" });
    let mut struct_enc = Vec::with_capacity(32 * 3);
    struct_enc.extend_from_slice(&agent_typehash);
    struct_enc.extend_from_slice(&source_hash);
    struct_enc.extend_from_slice(connection_id);
    let struct_hash = keccak256(&struct_enc);

    let mut pre = [0u8; 66];
    pre[0] = 0x19;
    pre[1] = 0x01;
    pre[2..34].copy_from_slice(&domain_separator);
    pre[34..66].copy_from_slice(&struct_hash);
    keccak256(&pre)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hl_eip712_golden_vector() {
        let pk = "0x0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let signer = HlSigner::from_hex(pk, None, true).unwrap();
        let nonce = 1796900000001u64;
        let order_action = HlOrderAction {
            kind: "order",
            orders: vec![HlOrderWire {
                a: 110005,
                b: true,
                p: "105.12".into(),
                s: "0.5".into(),
                r: false,
                t: HlOrderTypeWire::Limit {
                    limit: HlLimitTif { tif: "Alo".into() },
                },
                c: Some("0x00000000000000000000000000000001".into()),
            }],
            grouping: "na",
        };
        let ah = HlSigner::action_hash(&order_action, None, nonce, None).unwrap();
        assert_eq!(
            hex::encode(ah),
            "0aacab33ce8914f4682616d6eff9bae3b73feb98f8fa2162014bbc64d5376f58"
        );
        let sig = signer.sign_l1_action(&order_action, None, nonce, None).unwrap();
        assert_eq!(
            sig.r,
            "0x380db16b24da543ce09678485234af4ea6b79fa85489f0d2203fcaa16f901307"
        );
        assert_eq!(
            sig.s,
            "0xdb31fbb21419e16d45176a6add3420046829af7d4d7f3442f5eb70878eb5e2e"
        );
        assert_eq!(sig.v, 28);
    }
}
