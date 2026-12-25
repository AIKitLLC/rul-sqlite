//! Lightweight refinement types for lossless ingestion (issue #363).
//!
//! Complements the CSV/TSV `[-2^53, 2^53]` fallback (#361 / PR #375) with
//! explicit, fail-closed, zero-dependency column types that avoid silent `f64`
//! rounding and bypass `.dict` bloat for fixed-width hashes and addresses:
//! - [`SafeInt53`]: integers guaranteed exact in IEEE-754 `f64` (`[-2^53, 2^53]`).
//! - [`U256`]: exact 256-bit unsigned integers (big-endian `[u8; 32]`) with
//!   overflow-checked decimal and hex codecs for wei / token base-unit amounts.
//! - [`FixedSizeBinaryColumn`]: flat contiguous byte storage for 20-byte
//!   addresses and 32-byte hashes (`width * rows` bytes, zero `.dict` overhead).

use std::fmt;

/// Maximum magnitude of an integer guaranteed exact in IEEE-754 `f64` (`2^53`).
pub const MAX_SAFE_INT53: i128 = 1_i128 << 53;

/// Supported fixed binary widths matching blockchain addresses and hashes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FixedWidth {
    /// 20-byte fixed width (e.g., Ethereum / EVM account or contract address).
    Address20 = 20,
    /// 32-byte fixed width (e.g., tx/block hash, Merkle root, SHA-256 digest).
    Hash32 = 32,
}

impl FixedWidth {
    #[inline]
    pub const fn byte_len(self) -> usize {
        self as usize
    }

    pub const fn from_byte_len(len: usize) -> Result<Self, RefinementError> {
        match len {
            20 => Ok(Self::Address20),
            32 => Ok(Self::Hash32),
            other => Err(RefinementError::UnsupportedFixedWidth { width: other }),
        }
    }
}

/// Column-level refinement descriptor checked fail-closed at ingest boundaries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RefinementKind {
    SafeInt53,
    U256,
    FixedSizeBinary(FixedWidth),
}

/// Fail-closed validation or decoding error for refinement types.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefinementError {
    Int53OutOfRange { raw: String },
    InvalidInteger { raw: String },
    U256Overflow { raw: String },
    UnsupportedFixedWidth { width: usize },
    FixedLengthMismatch { expected: usize, actual: usize },
    InvalidHex { raw: String },
    CorruptStorage { reason: &'static str },
}

impl fmt::Display for RefinementError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Int53OutOfRange { raw } => {
                write!(
                    f,
                    "value {raw:?} exceeds SafeInt53 exact range [-2^53, 2^53]"
                )
            }
            Self::InvalidInteger { raw } => write!(f, "invalid integer literal {raw:?}"),
            Self::U256Overflow { raw } => {
                write!(f, "value {raw:?} overflows unsigned 256-bit range")
            }
            Self::UnsupportedFixedWidth { width } => {
                write!(
                    f,
                    "unsupported FixedSizeBinary width {width} (expected 20 or 32)"
                )
            }
            Self::FixedLengthMismatch { expected, actual } => {
                write!(
                    f,
                    "FixedSizeBinary length mismatch: expected {expected} bytes, got {actual}"
                )
            }
            Self::InvalidHex { raw } => write!(f, "invalid hex literal {raw:?}"),
            Self::CorruptStorage { reason } => {
                write!(f, "corrupt refinement column bytes: {reason}")
            }
        }
    }
}

impl std::error::Error for RefinementError {}

/// Integer refined to the IEEE-754 `f64` exact integer interval `[-2^53, 2^53]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SafeInt53(i64);

impl SafeInt53 {
    pub fn new(value: i128) -> Result<Self, RefinementError> {
        if !(-MAX_SAFE_INT53..=MAX_SAFE_INT53).contains(&value) {
            return Err(RefinementError::Int53OutOfRange {
                raw: value.to_string(),
            });
        }
        Ok(Self(value as i64))
    }

    pub fn from_i64(value: i64) -> Result<Self, RefinementError> {
        Self::new(i128::from(value))
    }

    pub fn parse_str(raw: &str) -> Result<Self, RefinementError> {
        let digits = raw.strip_prefix(['+', '-']).unwrap_or(raw);
        if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
            return Err(RefinementError::InvalidInteger {
                raw: raw.to_string(),
            });
        }
        let parsed = raw
            .parse::<i128>()
            .map_err(|_| RefinementError::Int53OutOfRange {
                raw: raw.to_string(),
            })?;
        Self::new(parsed)
    }

    #[inline]
    pub const fn as_i64(self) -> i64 {
        self.0
    }

    /// Exact lossless conversion to `f64` (guaranteed by the `[-2^53, 2^53]` invariant).
    #[inline]
    pub const fn as_f64(self) -> f64 {
        self.0 as f64
    }
}

/// Validates a batch of integer literals as [`SafeInt53`] and emits exact `f64` values.
pub fn validate_safe_int53_batch(values: &[i128]) -> Result<Vec<f64>, RefinementError> {
    let mut out = Vec::with_capacity(values.len());
    for &v in values {
        out.push(SafeInt53::new(v)?.as_f64());
    }
    Ok(out)
}

/// Exact 256-bit unsigned integer stored in canonical big-endian byte order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct U256([u8; 32]);

impl U256 {
    pub const ZERO: Self = Self([0u8; 32]);

    pub const fn from_be_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn to_be_bytes(self) -> [u8; 32] {
        self.0
    }

    pub fn from_u128(value: u128) -> Self {
        let mut bytes = [0u8; 32];
        bytes[16..].copy_from_slice(&value.to_be_bytes());
        Self(bytes)
    }

    /// Parses an unsigned base-10 integer string with exact overflow checking.
    pub fn from_decimal_str(raw: &str) -> Result<Self, RefinementError> {
        if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
            return Err(RefinementError::InvalidInteger {
                raw: raw.to_string(),
            });
        }
        let mut acc = [0u8; 32];
        for &b in raw.as_bytes() {
            let mut carry = u16::from(b - b'0');
            for slot in acc.iter_mut().rev() {
                let prod = u16::from(*slot) * 10 + carry;
                *slot = (prod & 0xFF) as u8;
                carry = prod >> 8;
            }
            if carry != 0 {
                return Err(RefinementError::U256Overflow {
                    raw: raw.to_string(),
                });
            }
        }
        Ok(Self(acc))
    }

    /// Formats the 256-bit value as a canonical base-10 string without leading zeros.
    pub fn to_decimal_str(self) -> String {
        if self.0 == [0u8; 32] {
            return "0".to_string();
        }
        let mut limbs = self.0;
        let mut digits = Vec::with_capacity(78);
        while limbs.iter().any(|&b| b != 0) {
            let mut rem = 0u16;
            for slot in &mut limbs {
                let cur = (rem << 8) | u16::from(*slot);
                *slot = (cur / 10) as u8;
                rem = cur % 10;
            }
            digits.push(b'0' + rem as u8);
        }
        digits.reverse();
        // SAFETY invariant: all bytes are ASCII digits `'0'..='9'`.
        String::from_utf8(digits).unwrap_or_default()
    }

    /// Parses a hex string (optional `0x`/`0X` prefix) of at most 64 hex digits.
    pub fn from_hex_str(raw: &str) -> Result<Self, RefinementError> {
        let stripped = raw
            .strip_prefix("0x")
            .or_else(|| raw.strip_prefix("0X"))
            .unwrap_or(raw);
        if stripped.is_empty() || stripped.len() > 64 {
            return Err(RefinementError::InvalidHex {
                raw: raw.to_string(),
            });
        }
        let mut padded = [b'0'; 64];
        padded[64 - stripped.len()..].copy_from_slice(stripped.as_bytes());
        let mut out = [0u8; 32];
        decode_hex_into(&padded, &mut out, raw)?;
        Ok(Self(out))
    }

    /// Formats the 256-bit value as `0x`-prefixed lowercase 64-nibble hex.
    pub fn to_hex_str(self) -> String {
        encode_hex_prefixed(&self.0)
    }
}

/// Flat contiguous storage for exact [`U256`] values (`32 B/row`, zero `.dict` bloat).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct U256Column {
    values: Vec<[u8; 32]>,
}

const U256_MAGIC: &[u8; 4] = b"RU25";
const FIXED_MAGIC: &[u8; 4] = b"RFXB";

impl U256Column {
    pub fn new() -> Self {
        Self { values: Vec::new() }
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub fn push(&mut self, value: U256) {
        self.values.push(value.to_be_bytes());
    }

    pub fn push_decimal_str(&mut self, raw: &str) -> Result<(), RefinementError> {
        self.push(U256::from_decimal_str(raw)?);
        Ok(())
    }

    pub fn get(&self, row: usize) -> Option<U256> {
        self.values.get(row).copied().map(U256::from_be_bytes)
    }

    pub fn byte_size(&self) -> usize {
        self.values.len() * 32
    }

    pub fn to_storage_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + self.values.len() * 32);
        out.extend_from_slice(U256_MAGIC);
        out.extend_from_slice(&(self.values.len() as u64).to_le_bytes());
        for v in &self.values {
            out.extend_from_slice(v);
        }
        out
    }

    pub fn from_storage_bytes(bytes: &[u8]) -> Result<Self, RefinementError> {
        if bytes.len() < 12 || &bytes[..4] != U256_MAGIC {
            return Err(RefinementError::CorruptStorage {
                reason: "bad U256 header",
            });
        }
        let rows = usize::try_from(u64::from_le_bytes(bytes[4..12].try_into().map_err(
            |_| RefinementError::CorruptStorage {
                reason: "truncated U256 row count",
            },
        )?))
        .map_err(|_| RefinementError::CorruptStorage {
            reason: "U256 row count overflow",
        })?;
        let expected = rows.checked_mul(32).and_then(|n| n.checked_add(12)).ok_or(
            RefinementError::CorruptStorage {
                reason: "U256 byte length overflow",
            },
        )?;
        if bytes.len() != expected {
            return Err(RefinementError::CorruptStorage {
                reason: "U256 payload length mismatch",
            });
        }
        let mut values = Vec::with_capacity(rows);
        for &chunk in bytes[12..].as_chunks::<32>().0 {
            values.push(chunk);
        }
        Ok(Self { values })
    }
}

/// Flat contiguous byte column for 20-byte addresses or 32-byte hashes
/// (`width * rows` bytes, zero `.dict` bloat).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FixedSizeBinaryColumn {
    width: FixedWidth,
    data: Vec<u8>,
}

impl FixedSizeBinaryColumn {
    pub fn new(width: FixedWidth) -> Self {
        Self {
            width,
            data: Vec::new(),
        }
    }

    #[inline]
    pub const fn width(&self) -> FixedWidth {
        self.width
    }

    pub fn len(&self) -> usize {
        self.data.len() / self.width.byte_len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    pub fn byte_size(&self) -> usize {
        self.data.len()
    }

    pub fn push_bytes(&mut self, value: &[u8]) -> Result<(), RefinementError> {
        let expected = self.width.byte_len();
        if value.len() != expected {
            return Err(RefinementError::FixedLengthMismatch {
                expected,
                actual: value.len(),
            });
        }
        self.data.extend_from_slice(value);
        Ok(())
    }

    pub fn push_hex(&mut self, raw: &str) -> Result<(), RefinementError> {
        let stripped = raw
            .strip_prefix("0x")
            .or_else(|| raw.strip_prefix("0X"))
            .unwrap_or(raw);
        let expected_bytes = self.width.byte_len();
        let expected_chars = expected_bytes * 2;
        if stripped.len() != expected_chars {
            return Err(RefinementError::FixedLengthMismatch {
                expected: expected_bytes,
                actual: stripped.len().div_ceil(2),
            });
        }
        let mut buf = [0u8; 32];
        decode_hex_into(stripped.as_bytes(), &mut buf[..expected_bytes], raw)?;
        self.data.extend_from_slice(&buf[..expected_bytes]);
        Ok(())
    }

    pub fn get(&self, row: usize) -> Option<&[u8]> {
        let w = self.width.byte_len();
        let start = row.checked_mul(w)?;
        self.data.get(start..start + w)
    }

    pub fn get_hex(&self, row: usize) -> Option<String> {
        self.get(row).map(encode_hex_prefixed)
    }

    pub fn to_storage_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(14 + self.data.len());
        out.extend_from_slice(FIXED_MAGIC);
        out.extend_from_slice(&(self.width.byte_len() as u16).to_le_bytes());
        out.extend_from_slice(&(self.len() as u64).to_le_bytes());
        out.extend_from_slice(&self.data);
        out
    }

    pub fn from_storage_bytes(bytes: &[u8]) -> Result<Self, RefinementError> {
        if bytes.len() < 14 || &bytes[..4] != FIXED_MAGIC {
            return Err(RefinementError::CorruptStorage {
                reason: "bad FixedSizeBinary header",
            });
        }
        let width_raw = u16::from_le_bytes(bytes[4..6].try_into().map_err(|_| {
            RefinementError::CorruptStorage {
                reason: "truncated width",
            }
        })?) as usize;
        let width = FixedWidth::from_byte_len(width_raw)?;
        let rows = usize::try_from(u64::from_le_bytes(bytes[6..14].try_into().map_err(
            |_| RefinementError::CorruptStorage {
                reason: "truncated row count",
            },
        )?))
        .map_err(|_| RefinementError::CorruptStorage {
            reason: "FixedSizeBinary row count overflow",
        })?;
        let expected = rows
            .checked_mul(width.byte_len())
            .and_then(|n| n.checked_add(14))
            .ok_or(RefinementError::CorruptStorage {
                reason: "FixedSizeBinary length overflow",
            })?;
        if bytes.len() != expected {
            return Err(RefinementError::CorruptStorage {
                reason: "FixedSizeBinary payload length mismatch",
            });
        }
        Ok(Self {
            width,
            data: bytes[14..].to_vec(),
        })
    }
}

/// Fail-closed string validator for ingest boundaries targeting a [`RefinementKind`].
pub fn validate_refinement_str(kind: RefinementKind, raw: &str) -> Result<(), RefinementError> {
    match kind {
        RefinementKind::SafeInt53 => {
            let _ = SafeInt53::parse_str(raw)?;
            Ok(())
        }
        RefinementKind::U256 => {
            let _ = U256::from_decimal_str(raw)?;
            Ok(())
        }
        RefinementKind::FixedSizeBinary(width) => {
            let mut tmp = FixedSizeBinaryColumn::new(width);
            tmp.push_hex(raw)
        }
    }
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_hex_into(hex: &[u8], out: &mut [u8], raw: &str) -> Result<(), RefinementError> {
    for (dst, pair) in out.iter_mut().zip(hex.as_chunks::<2>().0) {
        let hi = hex_nibble(pair[0]).ok_or_else(|| RefinementError::InvalidHex {
            raw: raw.to_string(),
        })?;
        let lo = hex_nibble(pair[1]).ok_or_else(|| RefinementError::InvalidHex {
            raw: raw.to_string(),
        })?;
        *dst = (hi << 4) | lo;
    }
    Ok(())
}

fn encode_hex_prefixed(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(2 + bytes.len() * 2);
    s.push_str("0x");
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0F) as usize] as char);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_int53_enforces_exact_bounds() {
        assert_eq!(
            SafeInt53::new(MAX_SAFE_INT53).unwrap().as_f64(),
            9_007_199_254_740_992.0
        );
        assert_eq!(
            SafeInt53::new(-MAX_SAFE_INT53).unwrap().as_f64(),
            -9_007_199_254_740_992.0
        );
        assert!(matches!(
            SafeInt53::new(MAX_SAFE_INT53 + 1),
            Err(RefinementError::Int53OutOfRange { .. })
        ));
        assert!(matches!(
            SafeInt53::parse_str("-9007199254740993"),
            Err(RefinementError::Int53OutOfRange { .. })
        ));
        assert!(matches!(
            SafeInt53::parse_str("12.5"),
            Err(RefinementError::InvalidInteger { .. })
        ));
        assert_eq!(
            validate_safe_int53_batch(&[-1, 0, MAX_SAFE_INT53])
                .unwrap()
                .len(),
            3
        );
    }

    #[test]
    fn u256_decimal_hex_and_storage_roundtrip() {
        let max_dec =
            "115792089237316195423570985008687907853269984665640564039457584007913129639935";
        let max = U256::from_decimal_str(max_dec).unwrap();
        assert_eq!(max.to_decimal_str(), max_dec);
        assert_eq!(max.to_be_bytes(), [0xFFu8; 32]);
        assert_eq!(U256::from_hex_str(&max.to_hex_str()).unwrap(), max);
        assert_eq!(U256::ZERO.to_decimal_str(), "0");

        let overflow =
            "115792089237316195423570985008687907853269984665640564039457584007913129639936";
        assert!(matches!(
            U256::from_decimal_str(overflow),
            Err(RefinementError::U256Overflow { .. })
        ));

        let mut col = U256Column::new();
        col.push_decimal_str("1000000000000000001").unwrap();
        col.push(max);
        assert_eq!(col.byte_size(), 64);
        let decoded = U256Column::from_storage_bytes(&col.to_storage_bytes()).unwrap();
        assert_eq!(decoded, col);
        assert_eq!(
            decoded.get(0).unwrap().to_decimal_str(),
            "1000000000000000001"
        );
        assert!(U256Column::from_storage_bytes(&col.to_storage_bytes()[..15]).is_err());
    }

    #[test]
    fn fixed_size_binary_enforces_width_and_roundtrips_compactly() {
        let mut addrs = FixedSizeBinaryColumn::new(FixedWidth::Address20);
        let addr_hex = "0xAbCdEf0123456789012345678901234567890123";
        addrs.push_hex(addr_hex).unwrap();
        assert_eq!(addrs.byte_size(), 20);
        assert_eq!(addrs.get_hex(0).unwrap(), addr_hex.to_ascii_lowercase());
        assert!(matches!(
            addrs.push_bytes(&[0u8; 32]),
            Err(RefinementError::FixedLengthMismatch {
                expected: 20,
                actual: 32
            })
        ));
        assert!(matches!(
            FixedWidth::from_byte_len(16),
            Err(RefinementError::UnsupportedFixedWidth { width: 16 })
        ));
        let re_addrs =
            FixedSizeBinaryColumn::from_storage_bytes(&addrs.to_storage_bytes()).unwrap();
        assert_eq!(re_addrs, addrs);

        let mut hashes = FixedSizeBinaryColumn::new(FixedWidth::Hash32);
        let h_hex = "0x1111111111111111111111111111111111111111111111111111111111111111";
        hashes.push_hex(h_hex).unwrap();
        assert_eq!(hashes.byte_size(), 32);
        assert_eq!(
            FixedSizeBinaryColumn::from_storage_bytes(&hashes.to_storage_bytes()).unwrap(),
            hashes
        );
        assert!(validate_refinement_str(
            RefinementKind::FixedSizeBinary(FixedWidth::Hash32),
            h_hex
        )
        .is_ok());
        assert!(validate_refinement_str(
            RefinementKind::FixedSizeBinary(FixedWidth::Address20),
            "0xzz"
        )
        .is_err());
    }
}
