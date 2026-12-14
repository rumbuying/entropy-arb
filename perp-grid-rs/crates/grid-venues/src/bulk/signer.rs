use crate::base58;
use anyhow::{anyhow, Result};
use ed25519_dalek::{Signer as _, SigningKey};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkTif {
    Gtc = 0,
    Ioc = 1,
    Alo = 2,
}

impl BulkTif {
    pub fn as_str(self) -> &'static str {
        match self {
            BulkTif::Gtc => "GTC",
            BulkTif::Ioc => "IOC",
            BulkTif::Alo => "ALO",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BulkSignedTx {
    pub body: Value,
    pub order_id: Option<String>,
    pub nonce: u64,
    pub message_bytes: Vec<u8>,
    pub signature: String,
}

/// Pure-Rust Ed25519 signer for Bulk Trade, verified bit-for-bit against `bulk-keychain 0.1.30`.
pub struct BulkSigner {
    signing_key: SigningKey,
    pub pubkey_bytes: [u8; 32],
    pub pubkey_b58: String,
    pub is_mainnet: bool,
    nonce: AtomicU64,
}

impl BulkSigner {
    pub fn from_secret_bytes(secret: &[u8], is_mainnet: bool) -> Result<Self> {
        if secret.len() != 32 && secret.len() != 64 {
            return Err(anyhow!(
                "Bulk secret key must be 32 or 64 bytes, got {}",
                secret.len()
            ));
        }
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&secret[..32]);
        let signing_key = SigningKey::from_bytes(&seed);
        let pubkey_bytes = signing_key.verifying_key().to_bytes();
        let pubkey_b58 = base58::encode(&pubkey_bytes);
        let now_ns = grid_core::now_ns().max(1) as u64;
        Ok(Self {
            signing_key,
            pubkey_bytes,
            pubkey_b58,
            is_mainnet,
            nonce: AtomicU64::new(now_ns),
        })
    }

    pub fn from_base58(secret_b58: &str, is_mainnet: bool) -> Result<Self> {
        let raw = base58::decode(secret_b58.trim())?;
        Self::from_secret_bytes(&raw, is_mainnet)
    }

    pub fn next_nonce(&self) -> u64 {
        let now = grid_core::now_ns().max(1) as u64;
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

    fn network_byte(&self) -> u8 {
        if self.is_mainnet {
            1
        } else {
            2
        }
    }

    /// Quantize positive float to exact Bulk 1e8 integer units (half-away-from-zero, matching SDK f64::round).
    fn scale_1e8(v: f64) -> Result<u64> {
        if !(v > 0.0 && v.is_finite()) {
            return Err(anyhow!("Bulk amount must be finite positive, got {v}"));
        }
        let scaled = (v * 1e8).round();
        if scaled < 1.0 || scaled > ((1u64 << 52) as f64) {
            return Err(anyhow!("Bulk scaled value out of exact range: {v}"));
        }
        Ok(scaled as u64)
    }

    fn compute_order_id(&self, canonical_action: &[u8], nonce: u64) -> String {
        let mut h = Sha256::new();
        h.update([0u8; 4]);
        h.update(canonical_action);
        h.update(self.pubkey_bytes);
        h.update(nonce.to_le_bytes());
        base58::encode(&h.finalize())
    }

    fn finalize_tx(
        &self,
        actions_json: Value,
        message_bytes: Vec<u8>,
        nonce: u64,
        order_id: Option<String>,
    ) -> BulkSignedTx {
        let sig_bytes = self.signing_key.sign(&message_bytes).to_bytes();
        let signature = base58::encode(&sig_bytes);
        let body = json!({
            "actions": actions_json,
            "nonce": nonce,
            "account": self.pubkey_b58,
            "signer": self.pubkey_b58,
            "signature": signature,
        });
        BulkSignedTx {
            body,
            order_id,
            nonce,
            message_bytes,
            signature,
        }
    }

    /// Sign a single Limit Order (`ALO` / `GTC` / `IOC`).
    pub fn sign_limit_order(
        &self,
        symbol: &str,
        is_buy: bool,
        price: f64,
        size: f64,
        tif: BulkTif,
        reduce_only: bool,
        nonce: u64,
    ) -> Result<BulkSignedTx> {
        let px_u = Self::scale_1e8(price)?;
        let sz_u = Self::scale_1e8(size)?;
        let sym_bytes = symbol.as_bytes();

        // Action bytes (variant 1 = Limit)
        let mut action = Vec::with_capacity(4 + 8 + sym_bytes.len() + 1 + 8 + 8 + 4 + 2);
        action.extend_from_slice(&1u32.to_le_bytes());
        action.extend_from_slice(&(sym_bytes.len() as u64).to_le_bytes());
        action.extend_from_slice(sym_bytes);
        action.push(if is_buy { 1 } else { 0 });
        action.extend_from_slice(&px_u.to_le_bytes());
        action.extend_from_slice(&sz_u.to_le_bytes());
        action.extend_from_slice(&(tif as u32).to_le_bytes());
        action.push(if reduce_only { 1 } else { 0 });
        action.push(0u8); // iso = false

        let order_id = self.compute_order_id(&action, nonce);

        // Full signable message: vec_len(1u64) || action || nonce(u64 LE) || pubkey(32) || net(1)
        let mut msg = Vec::with_capacity(8 + action.len() + 8 + 32 + 1);
        msg.extend_from_slice(&1u64.to_le_bytes());
        msg.extend_from_slice(&action);
        msg.extend_from_slice(&nonce.to_le_bytes());
        msg.extend_from_slice(&self.pubkey_bytes);
        msg.push(self.network_byte());

        let actions_json = json!([{
            "l": {
                "b": is_buy,
                "c": symbol,
                "i": false,
                "px": price,
                "r": reduce_only,
                "sz": size,
                "tif": tif.as_str(),
            }
        }]);
        Ok(self.finalize_tx(actions_json, msg, nonce, Some(order_id)))
    }

    /// Sign a single Cancel by native order_id (`cx`).
    pub fn sign_cancel(&self, symbol: &str, order_id: &str, nonce: u64) -> Result<BulkSignedTx> {
        let oid_bytes = base58::decode_32(order_id)?;
        let sym_bytes = symbol.as_bytes();

        let mut msg = Vec::with_capacity(8 + 4 + 8 + sym_bytes.len() + 32 + 8 + 32 + 1);
        msg.extend_from_slice(&1u64.to_le_bytes());
        msg.extend_from_slice(&3u32.to_le_bytes()); // variant 3 = Cancel
        msg.extend_from_slice(&(sym_bytes.len() as u64).to_le_bytes());
        msg.extend_from_slice(sym_bytes);
        msg.extend_from_slice(&oid_bytes);
        msg.extend_from_slice(&nonce.to_le_bytes());
        msg.extend_from_slice(&self.pubkey_bytes);
        msg.push(self.network_byte());

        let actions_json = json!([{
            "cx": {
                "c": symbol,
                "oid": order_id,
            }
        }]);
        Ok(self.finalize_tx(actions_json, msg, nonce, None))
    }

    /// Sign a CancelAll (`cxa`) for a list of symbols.
    pub fn sign_cancel_all(&self, symbols: &[String], nonce: u64) -> Result<BulkSignedTx> {
        let mut msg = Vec::with_capacity(64 + symbols.len() * 16);
        msg.extend_from_slice(&1u64.to_le_bytes());
        msg.extend_from_slice(&4u32.to_le_bytes()); // variant 4 = CancelAll
        msg.extend_from_slice(&(symbols.len() as u64).to_le_bytes());
        for sym in symbols {
            let b = sym.as_bytes();
            msg.extend_from_slice(&(b.len() as u64).to_le_bytes());
            msg.extend_from_slice(b);
        }
        msg.extend_from_slice(&nonce.to_le_bytes());
        msg.extend_from_slice(&self.pubkey_bytes);
        msg.push(self.network_byte());

        let actions_json = json!([{
            "cxa": {
                "c": symbols,
            }
        }]);
        Ok(self.finalize_tx(actions_json, msg, nonce, None))
    }

    /// Sign a V4 Native Market Stop Order (`st`, reduce-only conditional stop).
    pub fn sign_native_stop(
        &self,
        symbol: &str,
        is_buy: bool,
        size: f64,
        trigger_price: f64,
        nonce: u64,
    ) -> Result<BulkSignedTx> {
        let sz_u = Self::scale_1e8(size)?;
        let tr_u = Self::scale_1e8(trigger_price)?;
        let sym_bytes = symbol.as_bytes();

        // Canonical V4 Stop action bytes (variant 5):
        // u32(5) || sym_len(u64) || sym || is_buy(u8) || sz(u64) || trigger(u64) || lim(None=0) || iso(0) || builder(None=0) || slippage(None=0)
        let mut canonical = Vec::with_capacity(4 + 8 + sym_bytes.len() + 1 + 8 + 8 + 4);
        canonical.extend_from_slice(&5u32.to_le_bytes());
        canonical.extend_from_slice(&(sym_bytes.len() as u64).to_le_bytes());
        canonical.extend_from_slice(sym_bytes);
        canonical.push(if is_buy { 1 } else { 0 });
        canonical.extend_from_slice(&sz_u.to_le_bytes());
        canonical.extend_from_slice(&tr_u.to_le_bytes());
        canonical.extend_from_slice(&[0u8; 4]); // limit=None, iso=false, + 2 V4 absent option tags

        // Deployed root hash uses the 6-field prefix (excludes last 2 V4 extension bytes)
        let hash_prefix = &canonical[..canonical.len() - 2];
        let order_id = self.compute_order_id(hash_prefix, nonce);

        // V4 framed message: [0xff; 8] || b"bulk-actions\x04" || 1u64 || canonical || nonce || pubkey || net
        let mut msg = Vec::with_capacity(8 + 13 + 8 + canonical.len() + 8 + 32 + 1);
        msg.extend_from_slice(&[0xffu8; 8]);
        msg.extend_from_slice(b"bulk-actions");
        msg.push(0x04);
        msg.extend_from_slice(&1u64.to_le_bytes());
        msg.extend_from_slice(&canonical);
        msg.extend_from_slice(&nonce.to_le_bytes());
        msg.extend_from_slice(&self.pubkey_bytes);
        msg.push(self.network_byte());

        let actions_json = json!([{
            "st": {
                "c": symbol,
                "d": is_buy,
                "i": false,
                "lim": Value::Null,
                "sz": size,
                "tr": trigger_price,
            }
        }]);
        Ok(self.finalize_tx(actions_json, msg, nonce, Some(order_id)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exact golden vectors captured directly from official `bulk-keychain 0.1.30`!
    #[test]
    fn test_bulk_golden_vectors_match_official_sdk_bit_exact() {
        let secret = [0x11u8; 32];
        let signer = BulkSigner::from_secret_bytes(&secret, true).unwrap();
        assert_eq!(
            signer.pubkey_b58,
            "F25s3DdjXdCxYBhh2z8FBusVEMT4b9bGNFVKJi3wFoF4"
        );

        // 1. ALO buy limit order
        let t1 = signer
            .sign_limit_order("HYPE-USD", true, 73.45, 1.01536243, BulkTif::Alo, false, 1794000000000000001)
            .unwrap();
        assert_eq!(
            t1.order_id.as_deref(),
            Some("8csT88M7oZH6BJJrorDjK7QqjqsdMuDvLtTMV3xeqPqr")
        );
        assert_eq!(
            hex::encode(&t1.message_bytes),
            "0100000000000000010000000800000000000000485950452d5553440140cecbb501000000f3510d060000000002000000000001000db77e91e518d04ab232742bb4ab3a1368bd4615e4e6d0224ab71a016baf8520a332c977873701"
        );
        assert_eq!(
            t1.signature,
            "39Cf9nbqh3fb72UEaay2JSptDjYbiiBEqG4fpdGgEAq1666FkH7c9uAL2kKCFVtSP7YKViKT9j9rZgbBRRbU6MGP"
        );

        // 2. GTC sell reduce_only limit order
        let t2 = signer
            .sign_limit_order("BTC-USD", false, 95123.5, 0.01, BulkTif::Gtc, true, 1794000000000000002)
            .unwrap();
        assert_eq!(
            t2.order_id.as_deref(),
            Some("Eu8kW1GeSTQ75kebGKjSHMvo9EN5QM5AQue98oqNFK5G")
        );
        assert_eq!(
            t2.signature,
            "5aZMb5AhJ3FqkMTB4asJKKCNFhXgoTWDE9nHFtrGoR1DGNC1hT86q9SgYvLMD71U9bfk55kyJjB5Db4U22pQKMyg"
        );

        // 3. IOC sell reduce_only limit order
        let t3 = signer
            .sign_limit_order("HYPE-USD", false, 70.0, 5.0, BulkTif::Ioc, true, 1794000000000000003)
            .unwrap();
        assert_eq!(
            t3.order_id.as_deref(),
            Some("FGKNud12ViAkg2Md3fUqdUNdY8gArRgbb2o7WLFBinEG")
        );
        assert_eq!(
            t3.signature,
            "5cNwvs6K95QeRzRFYxbo9sDs94E88aXAHgMJWSQRr8xvaf6oeDMqxgnmHAuuh8i7J1Qq3BJhiQUrUQmXFRxnX25N"
        );

        // 4. Cancel
        let c1 = signer
            .sign_cancel(
                "HYPE-USD",
                "8csT88M7oZH6BJJrorDjK7QqjqsdMuDvLtTMV3xeqPqr",
                1794000000000000004,
            )
            .unwrap();
        assert_eq!(
            c1.signature,
            "4wtvfStVAmuADu2m2XzYVaSMkBUv9s54nDGraoixhnm9ovHMnJ2GdLNEuV4RAoDqVjLNaDhKTMJJDCAJNZky7tA8"
        );

        // 5. CancelAll
        let ca1 = signer
            .sign_cancel_all(&["HYPE-USD".to_string()], 1794000000000000005)
            .unwrap();
        assert_eq!(
            ca1.signature,
            "2hWuAcvg8CJymfPTmpYUixhfftTKyvuxJpoBPogAePALCvv2pc7M2RpEtcVHeimeLbMznt8pSmd8D361w1FpMMdz"
        );

        // 6. V4 Native Stop Order
        let st1 = signer
            .sign_native_stop("HYPE-USD", false, 5.0, 70.5, 1794000000000000006)
            .unwrap();
        assert_eq!(
            hex::encode(&st1.message_bytes),
            "ffffffffffffffff62756c6b2d616374696f6e73040100000000000000050000000800000000000000485950452d555344000065cd1d00000000807636a4010000000000000006000db77e91e518d04ab232742bb4ab3a1368bd4615e4e6d0224ab71a016baf8520a332c977873701"
        );
        assert_eq!(
            st1.signature,
            "2KW3R71YLHBHNss1QDUhMQiKuiUNWfXVJr7iDPAbRoACcL2tNP5X3iLaB1oAowvrkVM8RLJy2vUEBqt1ZRNJb9Be"
        );
    }
}
