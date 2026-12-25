//! Standard-alphabet base64 (RFC 4648, with padding), hand-rolled
//! for the frame wire format (issue #93: no new dependencies).
//! Decode is strict about characters and length — garbage in is a
//! clean `Err`, never a panic and never a silent truncation.

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn encode(data: &[u8]) -> String {
    let cap = data.len().div_ceil(3).checked_mul(4).unwrap_or(data.len());
    let mut out = String::with_capacity(cap);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn val(b: u8) -> Option<u32> {
    match b {
        b'A'..=b'Z' => Some((b - b'A') as u32),
        b'a'..=b'z' => Some((b - b'a' + 26) as u32),
        b'0'..=b'9' => Some((b - b'0' + 52) as u32),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

pub fn decode(s: &str) -> Result<Vec<u8>, String> {
    let bytes = s.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return Err(format!("invalid base64 length {}", bytes.len()));
    }
    let cap = (bytes.len() / 4)
        .checked_mul(3)
        .ok_or_else(|| "base64 output length overflow".to_string())?;
    let mut out = Vec::new();
    out.try_reserve_exact(cap)
        .map_err(|_| "base64 output allocation failed".to_string())?;
    for (i, chunk) in bytes.chunks(4).enumerate() {
        let last = i == bytes.len() / 4 - 1;
        let pad = chunk.iter().filter(|&&c| c == b'=').count();
        if pad > 0 && (!last || pad > 2 || chunk[..4 - pad].contains(&b'=')) {
            return Err("invalid base64 padding".to_string());
        }
        let mut n: u32 = 0;
        for (j, &c) in chunk.iter().enumerate() {
            let v = if c == b'=' {
                0
            } else {
                val(c).ok_or_else(|| format!("invalid base64 byte {c:#x}"))?
            };
            n |= v << (18 - 6 * j);
        }
        // RFC 4648 §3.5: non-canonical trailing pad bits must be zero.
        if (pad == 1 && (n & 0xFF) != 0) || (pad == 2 && (n & 0xFFFF) != 0) {
            return Err("non-zero base64 padding bits".to_string());
        }
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_rejects_garbage() {
        for len in 1..=17usize {
            let data: Vec<u8> = (0..len).map(|i| (i * 37 + 5) as u8).collect();
            assert_eq!(decode(&encode(&data)).unwrap(), data);
        }
        assert_eq!(encode(&[0u8; 16]), "AAAAAAAAAAAAAAAAAAAAAA==");
        assert!(decode("!!!not-base64!!!").is_err());
        assert!(decode("abc").is_err()); // length not a multiple of 4
        assert!(decode("").is_err());
        assert!(decode("AA==AA==").is_err()); // padding mid-stream
    }
}
