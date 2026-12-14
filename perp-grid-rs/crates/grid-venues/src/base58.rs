use anyhow::{anyhow, Result};

const ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

pub fn encode(input: &[u8]) -> String {
    if input.is_empty() {
        return String::new();
    }
    let zeros = input.iter().take_while(|&&b| b == 0).count();
    let mut digits: Vec<u8> = Vec::with_capacity(input.len() * 138 / 100 + 1);
    for &byte in input {
        let mut carry = byte as u32;
        for d in &mut digits {
            carry += (*d as u32) << 8;
            *d = (carry % 58) as u8;
            carry /= 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }
    let mut out = String::with_capacity(zeros + digits.len());
    for _ in 0..zeros {
        out.push('1');
    }
    for &d in digits.iter().rev() {
        out.push(ALPHABET[d as usize] as char);
    }
    out
}

pub fn decode(input: &str) -> Result<Vec<u8>> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let zeros = input.bytes().take_while(|&b| b == b'1').count();
    let mut bytes: Vec<u8> = Vec::with_capacity(input.len() * 733 / 1000 + 1);
    for ch in input.bytes() {
        let val = ALPHABET
            .iter()
            .position(|&a| a == ch)
            .ok_or_else(|| anyhow!("invalid base58 char: {}", ch as char))?
            as u32;
        let mut carry = val;
        for b in &mut bytes {
            carry += (*b as u32) * 58;
            *b = (carry & 0xff) as u8;
            carry >>= 8;
        }
        while carry > 0 {
            bytes.push((carry & 0xff) as u8);
            carry >>= 8;
        }
    }
    let mut out = Vec::with_capacity(zeros + bytes.len());
    out.resize(zeros, 0u8);
    out.extend(bytes.iter().rev());
    Ok(out)
}

pub fn decode_32(input: &str) -> Result<[u8; 32]> {
    let raw = decode(input)?;
    if raw.len() != 32 {
        return Err(anyhow!(
            "expected 32-byte base58 value, got {} bytes",
            raw.len()
        ));
    }
    let mut arr = [0u8; 32];
    arr.copy_from_slice(&raw);
    Ok(arr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_base58_roundtrip() {
        let bytes = [0u8, 0, 1, 2, 3, 255, 128, 64];
        let enc = encode(&bytes);
        assert!(enc.starts_with("11"));
        let dec = decode(&enc).unwrap();
        assert_eq!(dec, bytes);
    }
}
