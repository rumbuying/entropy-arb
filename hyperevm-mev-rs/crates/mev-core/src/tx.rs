use anyhow::{anyhow, Context, Result};
use k256::ecdsa::{SigningKey, VerifyingKey};
use tiny_keccak::{Hasher, Keccak};

/// Pure-Rust Keccak-256 hash.
pub fn keccak256(data: &[u8]) -> [u8; 32] {
    let mut hasher = Keccak::v256();
    hasher.update(data);
    let mut out = [0u8; 32];
    hasher.finalize(&mut out);
    out
}

/// Unsigned EIP-1559 (Type-2) Ethereum transaction fields.
#[derive(Debug, Clone)]
pub struct Eip1559Tx {
    pub chain_id: u64,
    pub nonce: u64,
    pub max_priority_fee_per_gas: u128,
    pub max_fee_per_gas: u128,
    pub gas_limit: u64,
    pub to: [u8; 20],
    pub value: u128,
    pub data: Vec<u8>,
}

/// Signed EIP-1559 transaction ready for `eth_sendRawTransaction`.
#[derive(Debug, Clone)]
pub struct SignedTx {
    pub raw_tx: Vec<u8>,
    pub tx_hash: [u8; 32],
}

impl SignedTx {
    pub fn tx_hash_hex(&self) -> String {
        format!("0x{}", hex::encode(self.tx_hash))
    }

    pub fn raw_tx_hex(&self) -> String {
        format!("0x{}", hex::encode(&self.raw_tx))
    }
}

/// Secp256k1 transaction signer that NEVER exposes its secret key in `Debug` output.
pub struct EvmSigner {
    key: SigningKey,
    address: [u8; 20],
}

impl std::fmt::Debug for EvmSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EvmSigner")
            .field("address", &format!("0x{}", hex::encode(self.address)))
            .finish()
    }
}

impl EvmSigner {
    /// Parses a 32-byte hex private key (with or without `0x` prefix).
    pub fn from_hex(secret_hex: &str) -> Result<Self> {
        let trimmed = secret_hex
            .trim()
            .strip_prefix("0x")
            .or_else(|| secret_hex.trim().strip_prefix("0X"))
            .unwrap_or(secret_hex.trim());
        let bytes = hex::decode(trimmed).context("invalid private key hex")?;
        if bytes.len() != 32 {
            return Err(anyhow!(
                "private key must be 32 bytes (64 hex chars), got {} bytes",
                bytes.len()
            ));
        }
        let key = SigningKey::from_slice(&bytes).context("invalid secp256k1 private key")?;
        let verify: VerifyingKey = *key.verifying_key();
        let uncompressed = verify.to_encoded_point(false);
        let pub_bytes = uncompressed.as_bytes();
        if pub_bytes.len() != 65 || pub_bytes[0] != 0x04 {
            return Err(anyhow!("unexpected uncompressed secp256k1 pubkey format"));
        }
        let hash = keccak256(&pub_bytes[1..65]);
        let mut address = [0u8; 20];
        address.copy_from_slice(&hash[12..32]);
        Ok(Self { key, address })
    }

    pub fn address(&self) -> [u8; 20] {
        self.address
    }

    pub fn address_hex(&self) -> String {
        format!("0x{}", hex::encode(self.address))
    }

    /// Signs an EIP-1559 (Type-2) transaction per EIP-2718 + EIP-1559 + EIP-2 low-S normalization.
    pub fn sign_eip1559(&self, tx: &Eip1559Tx) -> Result<SignedTx> {
        let mut unsigned_items: Vec<Vec<u8>> = Vec::with_capacity(9);
        unsigned_items.push(rlp_encode_u64(tx.chain_id));
        unsigned_items.push(rlp_encode_u64(tx.nonce));
        unsigned_items.push(rlp_encode_u128(tx.max_priority_fee_per_gas));
        unsigned_items.push(rlp_encode_u128(tx.max_fee_per_gas));
        unsigned_items.push(rlp_encode_u64(tx.gas_limit));
        unsigned_items.push(rlp_encode_bytes(&tx.to));
        unsigned_items.push(rlp_encode_u128(tx.value));
        unsigned_items.push(rlp_encode_bytes(&tx.data));
        unsigned_items.push(rlp_encode_list(&[])); // empty accessList

        let mut sighash_preimage = Vec::with_capacity(1 + 256);
        sighash_preimage.push(0x02);
        sighash_preimage.extend_from_slice(&rlp_encode_list(&unsigned_items));
        let sighash = keccak256(&sighash_preimage);

        let (sig, rec_id) = self
            .key
            .sign_prehash_recoverable(&sighash)
            .context("secp256k1 recoverable signing failed")?;

        // k256's sign_prehash_recoverable produces low-S normalized signatures with matching RecoveryId
        let y_parity: u64 = u64::from(rec_id.is_y_odd());
        let sig_bytes = sig.to_bytes(); // 64 bytes: r (32) || s (32)
        let r_trimmed = trim_leading_zeros(&sig_bytes[0..32]);
        let s_trimmed = trim_leading_zeros(&sig_bytes[32..64]);

        let mut signed_items = unsigned_items;
        signed_items.push(rlp_encode_u64(y_parity));
        signed_items.push(rlp_encode_bytes(r_trimmed));
        signed_items.push(rlp_encode_bytes(s_trimmed));

        let mut raw_tx = Vec::with_capacity(1 + 320 + tx.data.len());
        raw_tx.push(0x02);
        raw_tx.extend_from_slice(&rlp_encode_list(&signed_items));
        let tx_hash = keccak256(&raw_tx);

        Ok(SignedTx { raw_tx, tx_hash })
    }
}

fn trim_leading_zeros(b: &[u8]) -> &[u8] {
    let mut i = 0;
    while i < b.len() && b[i] == 0 {
        i += 1;
    }
    &b[i..]
}

pub fn rlp_encode_u64(v: u64) -> Vec<u8> {
    if v == 0 {
        return vec![0x80];
    }
    let be = v.to_be_bytes();
    rlp_encode_bytes(trim_leading_zeros(&be))
}

pub fn rlp_encode_u128(v: u128) -> Vec<u8> {
    if v == 0 {
        return vec![0x80];
    }
    let be = v.to_be_bytes();
    rlp_encode_bytes(trim_leading_zeros(&be))
}

pub fn rlp_encode_bytes(data: &[u8]) -> Vec<u8> {
    if data.len() == 1 && data[0] < 0x80 {
        return vec![data[0]];
    }
    if data.len() <= 55 {
        let mut out = Vec::with_capacity(1 + data.len());
        out.push(0x80 + data.len() as u8);
        out.extend_from_slice(data);
        out
    } else {
        let len_be = (data.len() as u64).to_be_bytes();
        let len_bytes = trim_leading_zeros(&len_be);
        let mut out = Vec::with_capacity(1 + len_bytes.len() + data.len());
        out.push(0xb7 + len_bytes.len() as u8);
        out.extend_from_slice(len_bytes);
        out.extend_from_slice(data);
        out
    }
}

pub fn rlp_encode_list(encoded_items: &[Vec<u8>]) -> Vec<u8> {
    let total_len: usize = encoded_items.iter().map(|i| i.len()).sum();
    let mut out = if total_len <= 55 {
        let mut v = Vec::with_capacity(1 + total_len);
        v.push(0xc0 + total_len as u8);
        v
    } else {
        let len_be = (total_len as u64).to_be_bytes();
        let len_bytes = trim_leading_zeros(&len_be);
        let mut v = Vec::with_capacity(1 + len_bytes.len() + total_len);
        v.push(0xf7 + len_bytes.len() as u8);
        v.extend_from_slice(len_bytes);
        v
    };
    for item in encoded_items {
        out.extend_from_slice(item);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use k256::ecdsa::{RecoveryId, Signature};

    #[test]
    fn test_known_anvil_key_address_derivation() {
        // Standard Foundry/Anvil account #0 private key -> 0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266
        let signer = EvmSigner::from_hex(
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        )
        .unwrap();
        assert_eq!(
            signer.address_hex(),
            "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266"
        );
        // Ensure Debug never prints private key material
        let dbg = format!("{:?}", signer);
        assert!(!dbg.contains("ac0974"));
        assert!(dbg.contains("0xf39fd6e5"));
    }

    #[test]
    fn test_rlp_and_eip1559_signature_recovery() {
        assert_eq!(rlp_encode_u64(0), vec![0x80]);
        assert_eq!(rlp_encode_u64(1), vec![0x01]);
        assert_eq!(rlp_encode_u64(127), vec![0x7f]);
        assert_eq!(rlp_encode_u64(128), vec![0x81, 0x80]);
        assert_eq!(rlp_encode_u64(999), vec![0x82, 0x03, 0xe7]);

        let signer = EvmSigner::from_hex(
            "0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80",
        )
        .unwrap();
        let tx = Eip1559Tx {
            chain_id: 999,
            nonce: 0,
            max_priority_fee_per_gas: 150_000_000, // 0.15 gwei
            max_fee_per_gas: 500_000_000,          // 0.50 gwei
            gas_limit: 750_000,
            to: [0x11u8; 20],
            value: 0,
            data: vec![0x92, 0xd7, 0x6b, 0x3a, 0xde, 0xad, 0xbe, 0xef],
        };
        let signed = signer.sign_eip1559(&tx).unwrap();
        assert_eq!(signed.raw_tx[0], 0x02);
        assert_eq!(signed.tx_hash, keccak256(&signed.raw_tx));

        // Verify signature recovers exact signer address using k256 VerifyingKey::recover_from_prehash
        let mut unsigned_items = vec![
            rlp_encode_u64(tx.chain_id),
            rlp_encode_u64(tx.nonce),
            rlp_encode_u128(tx.max_priority_fee_per_gas),
            rlp_encode_u128(tx.max_fee_per_gas),
            rlp_encode_u64(tx.gas_limit),
            rlp_encode_bytes(&tx.to),
            rlp_encode_u128(tx.value),
            rlp_encode_bytes(&tx.data),
            rlp_encode_list(&[]),
        ];
        let mut pre = vec![0x02];
        pre.extend_from_slice(&rlp_encode_list(&unsigned_items));
        let sighash = keccak256(&pre);
        let (sig, rec_id) = signer.key.sign_prehash_recoverable(&sighash).unwrap();
        let rec_vk = VerifyingKey::recover_from_prehash(
            &sighash,
            &Signature::from_slice(&sig.to_bytes()).unwrap(),
            RecoveryId::new(rec_id.is_y_odd(), false),
        )
        .unwrap();
        let rec_addr_hash = keccak256(&rec_vk.to_encoded_point(false).as_bytes()[1..65]);
        assert_eq!(&rec_addr_hash[12..32], &signer.address());
        unsigned_items.clear();
    }
}
