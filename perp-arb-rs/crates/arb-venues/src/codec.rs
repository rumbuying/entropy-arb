//! Minimal zero-dependency RFC 4648 Base64 and RFC 2104 HMAC-SHA256 helpers
//! built directly on `sha2::Sha256` (already in workspace dependencies).

use anyhow::{anyhow, Result};
use sha2::{Digest, Sha256};

const B64_ALPHA: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard RFC 4648 Base64 encoder with `=` padding.
pub fn b64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(((input.len() + 2) / 3) * 4);
    let mut i = 0;
    while i < input.len() {
        let b0 = input[i];
        let b1 = if i + 1 < input.len() { input[i + 1] } else { 0 };
        let b2 = if i + 2 < input.len() { input[i + 2] } else { 0 };

        out.push(B64_ALPHA[(b0 >> 2) as usize] as char);
        out.push(B64_ALPHA[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < input.len() {
            out.push(B64_ALPHA[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < input.len() {
            out.push(B64_ALPHA[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

/// Standard RFC 4648 Base64 decoder (tolerates whitespace and optional missing trailing `=`).
pub fn b64_decode(input: &str) -> Result<Vec<u8>> {
    let cleaned: Vec<u8> = input
        .bytes()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if cleaned.is_empty() {
        return Ok(Vec::new());
    }
    let val = |b: u8| -> Result<u8> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' | b'-' => Ok(62),
            b'/' | b'_' => Ok(63),
            _ => Err(anyhow!("invalid base64 byte: 0x{b:02x}")),
        }
    };
    let mut out = Vec::with_capacity((cleaned.len() * 3) / 4);
    let mut i = 0;
    while i < cleaned.len() {
        let rem = cleaned.len() - i;
        if rem == 1 {
            return Err(anyhow!("invalid base64 length"));
        }
        let c0 = val(cleaned[i])?;
        let c1 = val(cleaned[i + 1])?;
        out.push((c0 << 2) | (c1 >> 4));
        if rem >= 3 && cleaned[i + 2] != b'=' {
            let c2 = val(cleaned[i + 2])?;
            out.push((c1 << 4) | (c2 >> 2));
            if rem >= 4 && cleaned[i + 3] != b'=' {
                let c3 = val(cleaned[i + 3])?;
                out.push((c2 << 6) | c3);
            }
        }
        i += 4;
    }
    Ok(out)
}

/// Standard RFC 2104 HMAC-SHA256.
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let hashed = Sha256::digest(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut ipad = [0x36u8; BLOCK];
    let mut opad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }

    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    let out = outer.finalize();

    let mut res = [0u8; 32];
    res.copy_from_slice(&out);
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_base64_rfc4648_vectors() {
        let cases = [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ];
        for (plain, enc) in cases {
            assert_eq!(b64_encode(plain.as_bytes()), enc);
            assert_eq!(b64_decode(enc).unwrap(), plain.as_bytes());
        }
        let raw: Vec<u8> = (0u8..=255u8).collect();
        assert_eq!(b64_decode(&b64_encode(&raw)).unwrap(), raw);
    }

    #[test]
    fn test_hmac_sha256_rfc4231_and_ondo_vector() {
        // RFC 4231 test case 2: key = "Jefe", data = "what do ya want for nothing?"
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex::encode(mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // Exact Ondo Perps signer test vector from perp-grid-rs (matches Python hmac.new)
        let ondo_mac = hmac_sha256(
            b"super_secret_123",
            b"1700000000000GET/v1/perps/balance",
        );
        assert_eq!(
            hex::encode(ondo_mac),
            "c52bb0ce2e4f24bb57f4bbd67035bb1f881d6d93be1c33ef1d0e7dc3750a0b49"
        );
        let ondo_post = hmac_sha256(
            b"test_secret",
            b"1700000000000POST/v1/perps/orders{\"market\":\"BTC-USD.P\"}",
        );
        assert_eq!(
            hex::encode(ondo_post),
            "8978d51fb785b92f6fc9711bd912982dc203dcca41dfccf87f6c90cc7ac2b4f5"
        );
    }
}
