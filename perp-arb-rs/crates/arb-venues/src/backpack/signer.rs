//! Backpack Exchange Ed25519 request & WebSocket authentication signer.
//!
//! Reference: https://docs.backpack.exchange/#section/Authentication
//! Signing string format:
//!   `instruction=<instr>&<alphabetically sorted k=v pairs>&timestamp=<ms>&window=<ms>`
//! Signature: Base64(Ed25519_sign(signing_string))

use crate::codec::{b64_decode, b64_encode};
use anyhow::{anyhow, Result};
use ed25519_dalek::{Signer, SigningKey};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_WINDOW_MS: u64 = 5000;

pub struct BackpackSigner {
    signing_key: SigningKey,
    pub api_key_b64: String,
}

impl BackpackSigner {
    /// Create a signer from Base64-encoded `BACKPACK_API_KEY` and `BACKPACK_API_SECRET`.
    pub fn from_base64(api_key_b64: &str, api_secret_b64: &str) -> Result<Self> {
        let key_trimmed = api_key_b64.trim();
        let sec_raw = b64_decode(api_secret_b64.trim())
            .map_err(|e| anyhow!("invalid BACKPACK_API_SECRET base64: {e}"))?;
        let seed: [u8; 32] = match sec_raw.len() {
            32 => sec_raw
                .try_into()
                .map_err(|_| anyhow!("ed25519 seed conversion failed"))?,
            64 => sec_raw[..32]
                .try_into()
                .map_err(|_| anyhow!("ed25519 64B keypair seed conversion failed"))?,
            n => {
                return Err(anyhow!(
                    "BACKPACK_API_SECRET decoded length must be 32 or 64 bytes, got {n}"
                ))
            }
        };
        let signing_key = SigningKey::from_bytes(&seed);
        let derived_pub = b64_encode(signing_key.verifying_key().as_bytes());
        let api_key = if key_trimmed.is_empty() {
            derived_pub
        } else {
            key_trimmed.to_string()
        };
        Ok(Self {
            signing_key,
            api_key_b64: api_key,
        })
    }

    pub fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    /// Build canonical signing string and produce Base64 Ed25519 signature.
    pub fn sign_instruction(
        &self,
        instruction: &str,
        params: &[(String, String)],
        ts_ms: u64,
        window_ms: u64,
    ) -> String {
        let payload = build_signing_string(instruction, params, ts_ms, window_ms);
        let sig = self.signing_key.sign(payload.as_bytes());
        b64_encode(&sig.to_bytes())
    }

    /// Produce Backpack REST auth headers: `(X-API-Key, X-Signature, X-Timestamp, X-Window)`.
    pub fn rest_headers(
        &self,
        instruction: &str,
        params: &[(String, String)],
        window_ms: u64,
    ) -> [(String, String); 4] {
        let ts_ms = Self::now_ms();
        let sig = self.sign_instruction(instruction, params, ts_ms, window_ms);
        [
            ("X-API-Key".to_string(), self.api_key_b64.clone()),
            ("X-Signature".to_string(), sig),
            ("X-Timestamp".to_string(), ts_ms.to_string()),
            ("X-Window".to_string(), window_ms.to_string()),
        ]
    }

    /// Produce Backpack private WS SUBSCRIBE `signature` array: `[apiKey, sigB64, tsMs, windowMs]`.
    pub fn ws_subscribe_signature(&self, window_ms: u64) -> [String; 4] {
        let ts_ms = Self::now_ms();
        let sig = self.sign_instruction("subscribe", &[], ts_ms, window_ms);
        [
            self.api_key_b64.clone(),
            sig,
            ts_ms.to_string(),
            window_ms.to_string(),
        ]
    }
}

/// Build Backpack canonical signing payload string:
/// `instruction=<instr>&<sorted k=v>&timestamp=<ts>&window=<win>`
pub fn build_signing_string(
    instruction: &str,
    params: &[(String, String)],
    ts_ms: u64,
    window_ms: u64,
) -> String {
    let mut sorted: Vec<(&str, &str)> = params
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(b.1)));

    let mut s = format!("instruction={instruction}");
    for (k, v) in sorted {
        s.push('&');
        s.push_str(k);
        s.push('=');
        s.push_str(v);
    }
    s.push_str(&format!("&timestamp={ts_ms}&window={window_ms}"));
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signature, Verifier};

    #[test]
    fn test_signing_string_canonical_order() {
        let params = vec![
            ("symbol".into(), "SOL_USDC_PERP".into()),
            ("side".into(), "Bid".into()),
            ("price".into(), "100.5".into()),
            ("quantity".into(), "2".into()),
            ("postOnly".into(), "true".into()),
            ("orderType".into(), "Limit".into()),
        ];
        let s = build_signing_string("orderExecute", &params, 1700000000000, 5000);
        assert_eq!(
            s,
            "instruction=orderExecute&orderType=Limit&postOnly=true&price=100.5&quantity=2&side=Bid&symbol=SOL_USDC_PERP&timestamp=1700000000000&window=5000"
        );
    }

    #[test]
    fn test_ed25519_sign_and_verify() {
        let seed = [7u8; 32];
        let sk = SigningKey::from_bytes(&seed);
        let pk_b64 = b64_encode(sk.verifying_key().as_bytes());
        let sec_b64 = b64_encode(&seed);
        let signer = BackpackSigner::from_base64(&pk_b64, &sec_b64).unwrap();
        assert_eq!(signer.api_key_b64, pk_b64);

        let params = vec![("marketType".into(), "PERP".into())];
        let sig_b64 = signer.sign_instruction("orderQueryAll", &params, 1700000000000, 5000);
        let sig_bytes = b64_decode(&sig_b64).unwrap();
        let sig = Signature::from_slice(&sig_bytes).unwrap();
        let msg = build_signing_string("orderQueryAll", &params, 1700000000000, 5000);
        assert!(sk.verifying_key().verify(msg.as_bytes(), &sig).is_ok());
    }
}
