//! Strict, atomic NDJSON and RFC 7464 record writers with control/quote/escape hygiene.

use crate::parser::validate_record_str;
use crate::{ErrorKind, Limits, NdjsonError, LF, RFC7464_RS};

const HEX_LOWER: &[u8; 16] = b"0123456789abcdef";

/// Appends `s` formatted as a strictly escaped RFC 8259 JSON string literal
/// (including surrounding `"` quotes).
///
/// Escapes `"`, `\`, `\b`, `\f`, `\n`, `\r`, `\t`, and every other ASCII control
/// byte `0x00..=0x1F` (including RFC 7464's `\x1e` -> `\u001e`) using lowercase hex.
pub fn write_json_escaped_str(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    out.reserve(bytes.len() + 2);
    out.push(b'"');
    let mut run_start = 0;
    for (i, &b) in bytes.iter().enumerate() {
        let esc: &[u8] = match b {
            b'"' => b"\\\"",
            b'\\' => b"\\\\",
            0x08 => b"\\b",
            0x0C => b"\\f",
            b'\n' => b"\\n",
            b'\r' => b"\\r",
            b'\t' => b"\\t",
            0x00..=0x1F => {
                if run_start < i {
                    out.extend_from_slice(&bytes[run_start..i]);
                }
                let seq = [
                    b'\\',
                    b'u',
                    b'0',
                    b'0',
                    HEX_LOWER[usize::from(b >> 4)],
                    HEX_LOWER[usize::from(b & 0x0F)],
                ];
                out.extend_from_slice(&seq);
                run_start = i + 1;
                continue;
            }
            _ => continue,
        };
        if run_start < i {
            out.extend_from_slice(&bytes[run_start..i]);
        }
        out.extend_from_slice(esc);
        run_start = i + 1;
    }
    if run_start < bytes.len() {
        out.extend_from_slice(&bytes[run_start..]);
    }
    out.push(b'"');
}

/// Rejects raw frame-breaking control bytes (`\n`, `\r`, `\x1e`, or any `< 0x20`
/// outside `\t`) prior to emitting a single-line framed record.
#[inline]
fn reject_raw_framing_controls(bytes: &[u8], forbid_rs: bool) -> Result<(), NdjsonError> {
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' || b == b'\r' {
            return Err(NdjsonError::new(ErrorKind::UnescapedControlChar(b), i, 0));
        }
        if forbid_rs && b == RFC7464_RS {
            return Err(NdjsonError::new(ErrorKind::EmbeddedRecordSeparator, i, 0));
        }
        if b < 0x20 && b != b'\t' {
            return Err(NdjsonError::new(ErrorKind::UnescapedControlChar(b), i, 0));
        }
    }
    Ok(())
}

/// Validates a single-line JSON record strictly and appends `<json>\n` to `out`.
///
/// Atomic on error: if validation fails (invalid RFC 8259, lone surrogate,
/// leading zero, trailing comma, raw `\n`/`\r`/control byte, or limit breach),
/// `out` is left unchanged.
pub fn write_record_ndjson(
    out: &mut Vec<u8>,
    json_record: &str,
    limits: Limits,
) -> Result<(), NdjsonError> {
    let bytes = json_record.as_bytes();
    if bytes.len() > limits.max_record_bytes {
        return Err(NdjsonError::new(
            ErrorKind::MaxRecordBytesExceeded,
            limits.max_record_bytes,
            0,
        ));
    }
    reject_raw_framing_controls(bytes, false)?;
    validate_record_str(json_record, limits)?;
    out.reserve(bytes.len() + 1);
    out.extend_from_slice(bytes);
    out.push(LF);
    Ok(())
}

/// Validates a single-line JSON record strictly and appends `\x1e<json>\n` to `out`
/// per RFC 7464.
///
/// Rejects raw `\x1e` (embedded record separator), raw `\n`/`\r` (including
/// unstripped trailing LF), other raw control bytes (`< 0x20` except `\t`),
/// invalid RFC 8259 syntax, and limit breaches. Atomic on error.
pub fn write_record_rfc7464(
    out: &mut Vec<u8>,
    json_record: &str,
    limits: Limits,
) -> Result<(), NdjsonError> {
    let bytes = json_record.as_bytes();
    if bytes.len() > limits.max_record_bytes {
        return Err(NdjsonError::new(
            ErrorKind::MaxRecordBytesExceeded,
            limits.max_record_bytes,
            0,
        ));
    }
    if bytes.last() == Some(&LF) {
        return Err(NdjsonError::new(
            ErrorKind::UnstrippedTrailingLf,
            bytes.len() - 1,
            0,
        ));
    }
    reject_raw_framing_controls(bytes, true)?;
    validate_record_str(json_record, limits)?;
    out.reserve(bytes.len() + 2);
    out.push(RFC7464_RS);
    out.extend_from_slice(bytes);
    out.push(LF);
    Ok(())
}
