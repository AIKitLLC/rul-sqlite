//! Strict iterative RFC 8259 validator, zero-copy flat-object visitor,
//! string unescaper, and lossless `i64` parser.

use crate::{ErrorKind, Limits, NdjsonError};
use std::borrow::Cow;

/// Borrowed view of a flat JSON object field value.
///
/// Integers outside IEEE-754 `f64`'s exact `[-2^53, 2^53]` range (including
/// values larger than `i64::MAX` such as 256-bit ETH wei amounts) are preserved
/// verbatim as [`FieldValue::IntRaw`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldValue<'a> {
    Null,
    Bool(bool),
    /// Raw RFC 8259 integer token (no fraction `.` and no exponent `e`/`E`).
    IntRaw(&'a str),
    /// Raw RFC 8259 non-integer number token (contains `.` and/or `e`/`E`).
    NumRaw(&'a str),
    /// Raw JSON string body between quotes (may contain backslash escapes).
    StrRaw(&'a str),
    /// Raw validated JSON array or object slice (`[...]`, `{...}`).
    Nested(&'a str),
}

impl<'a> FieldValue<'a> {
    /// Parses [`FieldValue::IntRaw`] losslessly into `i64` without touching `f64`.
    #[inline]
    pub fn as_safe_i64(self) -> Result<i64, NdjsonError> {
        match self {
            FieldValue::IntRaw(raw) => safe_i64(raw),
            _ => Err(NdjsonError::new(ErrorKind::InvalidNumber, 0, 0)),
        }
    }

    /// Returns the raw token slice for string, integer, numeric, or nested values.
    #[inline]
    pub fn as_raw_str(self) -> Option<&'a str> {
        match self {
            FieldValue::IntRaw(s)
            | FieldValue::NumRaw(s)
            | FieldValue::StrRaw(s)
            | FieldValue::Nested(s) => Some(s),
            FieldValue::Null | FieldValue::Bool(_) => None,
        }
    }

    /// Unescapes [`FieldValue::StrRaw`] without allocating when no `\` is present.
    #[inline]
    pub fn unescape(self) -> Result<Cow<'a, str>, NdjsonError> {
        match self {
            FieldValue::StrRaw(raw) => unescape_str(raw),
            _ => Err(NdjsonError::new(ErrorKind::ExpectedValue, 0, 0)),
        }
    }
}

/// Zero-allocation container kind stack for depths up to 64 (single `u64` register),
/// spilling to a `Vec<u8>` only when a caller configures `max_depth > 64`.
struct DepthStack {
    inline_bits: u64,
    heap: Vec<u8>,
    depth: usize,
    max_depth: usize,
}

impl DepthStack {
    #[inline]
    fn new(max_depth: usize) -> Self {
        Self {
            inline_bits: 0,
            heap: Vec::new(),
            depth: 0,
            max_depth,
        }
    }

    #[inline]
    fn push(&mut self, is_object: bool, offset: usize) -> Result<(), NdjsonError> {
        if self.depth >= self.max_depth {
            return Err(NdjsonError::new(ErrorKind::MaxDepthExceeded, offset, 0));
        }
        if self.depth < 64 {
            let mask = 1_u64 << self.depth;
            if is_object {
                self.inline_bits |= mask;
            } else {
                self.inline_bits &= !mask;
            }
        } else {
            self.heap.push(u8::from(is_object));
        }
        self.depth += 1;
        Ok(())
    }

    #[inline]
    fn peek_is_object(&self) -> Option<bool> {
        if self.depth == 0 {
            return None;
        }
        let idx = self.depth - 1;
        if idx < 64 {
            Some(((self.inline_bits >> idx) & 1) != 0)
        } else {
            self.heap.get(idx - 64).map(|&b| b != 0)
        }
    }

    #[inline]
    fn pop(&mut self) -> Option<bool> {
        if self.depth == 0 {
            return None;
        }
        self.depth -= 1;
        if self.depth < 64 {
            Some(((self.inline_bits >> self.depth) & 1) != 0)
        } else {
            self.heap.pop().map(|b| b != 0)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    ExpectValue,
    ExpectValueOrEnd,
    ExpectKeyOrEnd,
    ExpectKey,
    ExpectColon,
    AfterValue,
}

#[inline]
fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

#[inline]
fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && is_ws(bytes[i]) {
        i += 1;
    }
    i
}

#[inline]
fn bump_tokens(tokens: &mut usize, max_tokens: usize, offset: usize) -> Result<(), NdjsonError> {
    if *tokens >= max_tokens {
        return Err(NdjsonError::new(ErrorKind::MaxTokensExceeded, offset, 0));
    }
    *tokens += 1;
    Ok(())
}

#[inline]
fn hex_val(b: u8) -> Option<u16> {
    match b {
        b'0'..=b'9' => Some(u16::from(b - b'0')),
        b'a'..=b'f' => Some(u16::from(b - b'a' + 10)),
        b'A'..=b'F' => Some(u16::from(b - b'A' + 10)),
        _ => None,
    }
}

#[inline]
fn parse_hex4(bytes: &[u8], start: usize) -> Result<u16, NdjsonError> {
    if start + 4 > bytes.len() {
        return Err(NdjsonError::new(ErrorKind::InvalidUnicodeEscape, start, 0));
    }
    let h0 =
        hex_val(bytes[start]).ok_or(NdjsonError::new(ErrorKind::InvalidUnicodeEscape, start, 0))?;
    let h1 = hex_val(bytes[start + 1]).ok_or(NdjsonError::new(
        ErrorKind::InvalidUnicodeEscape,
        start + 1,
        0,
    ))?;
    let h2 = hex_val(bytes[start + 2]).ok_or(NdjsonError::new(
        ErrorKind::InvalidUnicodeEscape,
        start + 2,
        0,
    ))?;
    let h3 = hex_val(bytes[start + 3]).ok_or(NdjsonError::new(
        ErrorKind::InvalidUnicodeEscape,
        start + 3,
        0,
    ))?;
    Ok((h0 << 12) | (h1 << 8) | (h2 << 4) | h3)
}

#[inline]
fn validate_escape(bytes: &[u8], bs_pos: usize) -> Result<usize, NdjsonError> {
    if bs_pos + 1 >= bytes.len() {
        return Err(NdjsonError::new(ErrorKind::UnexpectedEof, bs_pos, 0));
    }
    match bytes[bs_pos + 1] {
        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => Ok(bs_pos + 2),
        b'u' => {
            let unit = parse_hex4(bytes, bs_pos + 2)?;
            if (0xDC00..=0xDFFF).contains(&unit) {
                return Err(NdjsonError::new(ErrorKind::LoneSurrogate, bs_pos, 0));
            }
            if (0xD800..=0xDBFF).contains(&unit) {
                if bs_pos + 12 > bytes.len()
                    || bytes[bs_pos + 6] != b'\\'
                    || bytes[bs_pos + 7] != b'u'
                {
                    return Err(NdjsonError::new(ErrorKind::LoneSurrogate, bs_pos, 0));
                }
                let lo = parse_hex4(bytes, bs_pos + 8)?;
                if !(0xDC00..=0xDFFF).contains(&lo) {
                    return Err(NdjsonError::new(ErrorKind::LoneSurrogate, bs_pos + 6, 0));
                }
                return Ok(bs_pos + 12);
            }
            Ok(bs_pos + 6)
        }
        _ => Err(NdjsonError::new(ErrorKind::InvalidEscape, bs_pos, 0)),
    }
}

/// Scans a JSON string starting at the opening `"` byte.
/// Returns `(body_start, body_end, next_pos_after_closing_quote)`.
#[inline]
fn scan_string(bytes: &[u8], quote_pos: usize) -> Result<(usize, usize, usize), NdjsonError> {
    debug_assert_eq!(bytes[quote_pos], b'"');
    let body_start = quote_pos + 1;
    let mut i = body_start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return Ok((body_start, i, i + 1));
        }
        if b == b'\\' {
            i = validate_escape(bytes, i)?;
            continue;
        }
        if b < 0x20 {
            return Err(NdjsonError::new(ErrorKind::UnescapedControlChar(b), i, 0));
        }
        i += 1;
    }
    Err(NdjsonError::new(ErrorKind::UnexpectedEof, quote_pos, 0))
}

/// Scans an RFC 8259 number starting at `start`.
/// Returns `(next_pos, is_non_integer)`.
#[inline]
fn scan_number(bytes: &[u8], start: usize) -> Result<(usize, bool), NdjsonError> {
    let mut i = start;
    if i < bytes.len() && bytes[i] == b'-' {
        i += 1;
    }
    if i >= bytes.len() {
        return Err(NdjsonError::new(ErrorKind::InvalidNumber, start, 0));
    }
    match bytes[i] {
        b'0' => {
            i += 1;
            if i < bytes.len() && bytes[i].is_ascii_digit() {
                return Err(NdjsonError::new(ErrorKind::LeadingZero, start, 0));
            }
        }
        b'1'..=b'9' => {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
        }
        _ => return Err(NdjsonError::new(ErrorKind::InvalidNumber, start, 0)),
    }

    let mut is_non_int = false;
    if i < bytes.len() && bytes[i] == b'.' {
        is_non_int = true;
        i += 1;
        let frac_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == frac_start {
            return Err(NdjsonError::new(ErrorKind::InvalidNumber, start, 0));
        }
    }

    if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        is_non_int = true;
        i += 1;
        if i < bytes.len() && matches!(bytes[i], b'+' | b'-') {
            i += 1;
        }
        let exp_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == exp_start {
            return Err(NdjsonError::new(ErrorKind::InvalidNumber, start, 0));
        }
    }

    Ok((i, is_non_int))
}

#[inline]
fn scan_literal(bytes: &[u8], start: usize, lit: &[u8]) -> Result<usize, NdjsonError> {
    let end = start + lit.len();
    if end > bytes.len() || &bytes[start..end] != lit {
        return Err(NdjsonError::new(ErrorKind::ExpectedValue, start, 0));
    }
    Ok(end)
}

/// Validates one complete RFC 8259 JSON value starting at `start` (already pointing
/// at a non-whitespace byte) with initial container depth `base_depth`, updating
/// `tokens`. Returns the byte offset immediately after the value.
fn validate_value_span(
    bytes: &[u8],
    start: usize,
    base_depth: usize,
    limits: Limits,
    tokens: &mut usize,
) -> Result<usize, NdjsonError> {
    let mut stack = DepthStack::new(limits.max_depth);
    stack.depth = base_depth;
    // Note: base_depth frames are external (only used when validating a nested
    // value inside for_each_flat_field). Track our local floor so we stop as
    // soon as the nested value closes!
    let mut i = start;
    let mut state = State::ExpectValue;

    loop {
        i = skip_ws(bytes, i);
        if i >= bytes.len() {
            return Err(NdjsonError::new(ErrorKind::UnexpectedEof, i, 0));
        }
        let b = bytes[i];
        match state {
            State::ExpectValue | State::ExpectValueOrEnd => {
                if b == b']' {
                    if state == State::ExpectValueOrEnd && stack.depth > base_depth {
                        bump_tokens(tokens, limits.max_tokens, i)?;
                        stack.pop();
                        i += 1;
                        if stack.depth == base_depth {
                            return Ok(i);
                        }
                        state = State::AfterValue;
                        continue;
                    }
                    if stack.depth > base_depth && stack.peek_is_object() == Some(false) {
                        return Err(NdjsonError::new(ErrorKind::TrailingComma, i, 0));
                    }
                    return Err(NdjsonError::new(ErrorKind::ExpectedValue, i, 0));
                }
                match b {
                    b'{' => {
                        bump_tokens(tokens, limits.max_tokens, i)?;
                        stack.push(true, i)?;
                        i += 1;
                        state = State::ExpectKeyOrEnd;
                    }
                    b'[' => {
                        bump_tokens(tokens, limits.max_tokens, i)?;
                        stack.push(false, i)?;
                        i += 1;
                        state = State::ExpectValueOrEnd;
                    }
                    b'"' => {
                        bump_tokens(tokens, limits.max_tokens, i)?;
                        let (_, _, next) = scan_string(bytes, i)?;
                        i = next;
                        if stack.depth == base_depth {
                            return Ok(i);
                        }
                        state = State::AfterValue;
                    }
                    b't' => {
                        bump_tokens(tokens, limits.max_tokens, i)?;
                        i = scan_literal(bytes, i, b"true")?;
                        if stack.depth == base_depth {
                            return Ok(i);
                        }
                        state = State::AfterValue;
                    }
                    b'f' => {
                        bump_tokens(tokens, limits.max_tokens, i)?;
                        i = scan_literal(bytes, i, b"false")?;
                        if stack.depth == base_depth {
                            return Ok(i);
                        }
                        state = State::AfterValue;
                    }
                    b'n' => {
                        bump_tokens(tokens, limits.max_tokens, i)?;
                        i = scan_literal(bytes, i, b"null")?;
                        if stack.depth == base_depth {
                            return Ok(i);
                        }
                        state = State::AfterValue;
                    }
                    b'-' | b'0'..=b'9' => {
                        bump_tokens(tokens, limits.max_tokens, i)?;
                        let (next, _) = scan_number(bytes, i)?;
                        i = next;
                        if stack.depth == base_depth {
                            return Ok(i);
                        }
                        state = State::AfterValue;
                    }
                    _ => return Err(NdjsonError::new(ErrorKind::ExpectedValue, i, 0)),
                }
            }
            State::ExpectKeyOrEnd => {
                if b == b'}' {
                    bump_tokens(tokens, limits.max_tokens, i)?;
                    stack.pop();
                    i += 1;
                    if stack.depth == base_depth {
                        return Ok(i);
                    }
                    state = State::AfterValue;
                    continue;
                }
                if b != b'"' {
                    return Err(NdjsonError::new(ErrorKind::ExpectedKey, i, 0));
                }
                bump_tokens(tokens, limits.max_tokens, i)?;
                let (_, _, next) = scan_string(bytes, i)?;
                i = next;
                state = State::ExpectColon;
            }
            State::ExpectKey => {
                if b == b'}' {
                    return Err(NdjsonError::new(ErrorKind::TrailingComma, i, 0));
                }
                if b != b'"' {
                    return Err(NdjsonError::new(ErrorKind::ExpectedKey, i, 0));
                }
                bump_tokens(tokens, limits.max_tokens, i)?;
                let (_, _, next) = scan_string(bytes, i)?;
                i = next;
                state = State::ExpectColon;
            }
            State::ExpectColon => {
                if b != b':' {
                    return Err(NdjsonError::new(ErrorKind::ExpectedColon, i, 0));
                }
                i += 1;
                state = State::ExpectValue;
            }
            State::AfterValue => match b {
                b',' => {
                    let is_obj = stack.peek_is_object().ok_or(NdjsonError::new(
                        ErrorKind::TrailingGarbage,
                        i,
                        0,
                    ))?;
                    i += 1;
                    state = if is_obj {
                        State::ExpectKey
                    } else {
                        State::ExpectValue
                    };
                }
                b'}' => {
                    if stack.peek_is_object() != Some(true) {
                        return Err(NdjsonError::new(ErrorKind::ExpectedCommaOrEnd, i, 0));
                    }
                    bump_tokens(tokens, limits.max_tokens, i)?;
                    stack.pop();
                    i += 1;
                    if stack.depth == base_depth {
                        return Ok(i);
                    }
                }
                b']' => {
                    if stack.peek_is_object() != Some(false) {
                        return Err(NdjsonError::new(ErrorKind::ExpectedCommaOrEnd, i, 0));
                    }
                    bump_tokens(tokens, limits.max_tokens, i)?;
                    stack.pop();
                    i += 1;
                    if stack.depth == base_depth {
                        return Ok(i);
                    }
                }
                _ => return Err(NdjsonError::new(ErrorKind::ExpectedCommaOrEnd, i, 0)),
            },
        }
    }
}

/// Validates a single RFC 8259 record (valid UTF-8, size/depth/token bounds,
/// strict grammar, no trailing garbage) and returns the borrowed `&str`.
pub fn validate_record(record: &[u8], limits: Limits) -> Result<&str, NdjsonError> {
    if record.len() > limits.max_record_bytes {
        return Err(NdjsonError::new(
            ErrorKind::MaxRecordBytesExceeded,
            limits.max_record_bytes,
            0,
        ));
    }
    let text = std::str::from_utf8(record)
        .map_err(|e| NdjsonError::new(ErrorKind::InvalidUtf8, e.valid_up_to(), 0))?;
    validate_record_str(text, limits)?;
    Ok(text)
}

/// Internal validator for a record slice already proven valid UTF-8 and within `max_record_bytes`.
#[inline]
pub(crate) fn validate_record_str(record: &str, limits: Limits) -> Result<(), NdjsonError> {
    let bytes = record.as_bytes();
    let start = skip_ws(bytes, 0);
    if start >= bytes.len() {
        return Err(NdjsonError::new(ErrorKind::EmptyRecord, 0, 0));
    }
    let mut tokens = 0_usize;
    let end = validate_value_span(bytes, start, 0, limits, &mut tokens)?;
    let tail = skip_ws(bytes, end);
    if tail != bytes.len() {
        return Err(NdjsonError::new(ErrorKind::TrailingGarbage, tail, 0));
    }
    Ok(())
}

/// Single-pass strict RFC 8259 validation and zero-copy visitor over the top-level
/// fields of a JSON object record.
///
/// Keys and [`FieldValue::StrRaw`] values are borrowed raw (without quotes); call
/// [`unescape_str`] or [`unescape_into`] only when decoded text is needed.
/// [`FieldValue::IntRaw`] preserves integers outside IEEE-754 `f64`'s exact
/// `[-2^53, 2^53]` range (and arbitrary precision) losslessly.
/// Duplicate keys are emitted in source order so callers choose conflict policy.
///
/// Note: because parsing runs in a single streaming pass, `visit` may be invoked
/// for earlier fields before an error is detected later in the same record; callers
/// needing all-or-nothing commit semantics should buffer until `Ok` is returned or
/// call [`validate_record`] first.
///
/// Returns the number of top-level fields visited.
pub fn for_each_flat_field<'a, F>(
    record: &'a str,
    limits: Limits,
    mut visit: F,
) -> Result<usize, NdjsonError>
where
    F: FnMut(&'a str, FieldValue<'a>),
{
    let bytes = record.as_bytes();
    if bytes.len() > limits.max_record_bytes {
        return Err(NdjsonError::new(
            ErrorKind::MaxRecordBytesExceeded,
            limits.max_record_bytes,
            0,
        ));
    }
    let mut i = skip_ws(bytes, 0);
    if i >= bytes.len() {
        return Err(NdjsonError::new(ErrorKind::EmptyRecord, 0, 0));
    }
    if bytes[i] != b'{' {
        return Err(NdjsonError::new(ErrorKind::ExpectedObject, i, 0));
    }
    if limits.max_depth == 0 {
        return Err(NdjsonError::new(ErrorKind::MaxDepthExceeded, i, 0));
    }
    let mut tokens = 0_usize;
    bump_tokens(&mut tokens, limits.max_tokens, i)?;
    i += 1;

    let mut fields = 0_usize;
    i = skip_ws(bytes, i);
    if i >= bytes.len() {
        return Err(NdjsonError::new(ErrorKind::UnexpectedEof, i, 0));
    }
    if bytes[i] == b'}' {
        bump_tokens(&mut tokens, limits.max_tokens, i)?;
        let tail = skip_ws(bytes, i + 1);
        if tail != bytes.len() {
            return Err(NdjsonError::new(ErrorKind::TrailingGarbage, tail, 0));
        }
        return Ok(0);
    }

    loop {
        if i >= bytes.len() {
            return Err(NdjsonError::new(ErrorKind::UnexpectedEof, i, 0));
        }
        if bytes[i] == b'}' {
            return Err(NdjsonError::new(ErrorKind::TrailingComma, i, 0));
        }
        if bytes[i] != b'"' {
            return Err(NdjsonError::new(ErrorKind::ExpectedKey, i, 0));
        }
        bump_tokens(&mut tokens, limits.max_tokens, i)?;
        let (k_start, k_end, after_key) = scan_string(bytes, i)?;
        let key = &record[k_start..k_end];

        i = skip_ws(bytes, after_key);
        if i >= bytes.len() {
            return Err(NdjsonError::new(ErrorKind::UnexpectedEof, i, 0));
        }
        if bytes[i] != b':' {
            return Err(NdjsonError::new(ErrorKind::ExpectedColon, i, 0));
        }
        i = skip_ws(bytes, i + 1);
        if i >= bytes.len() {
            return Err(NdjsonError::new(ErrorKind::UnexpectedEof, i, 0));
        }

        let val = match bytes[i] {
            b'"' => {
                bump_tokens(&mut tokens, limits.max_tokens, i)?;
                let (v_start, v_end, next) = scan_string(bytes, i)?;
                i = next;
                FieldValue::StrRaw(&record[v_start..v_end])
            }
            b't' => {
                bump_tokens(&mut tokens, limits.max_tokens, i)?;
                i = scan_literal(bytes, i, b"true")?;
                FieldValue::Bool(true)
            }
            b'f' => {
                bump_tokens(&mut tokens, limits.max_tokens, i)?;
                i = scan_literal(bytes, i, b"false")?;
                FieldValue::Bool(false)
            }
            b'n' => {
                bump_tokens(&mut tokens, limits.max_tokens, i)?;
                i = scan_literal(bytes, i, b"null")?;
                FieldValue::Null
            }
            b'-' | b'0'..=b'9' => {
                bump_tokens(&mut tokens, limits.max_tokens, i)?;
                let v_start = i;
                let (next, is_non_int) = scan_number(bytes, i)?;
                i = next;
                let slice = &record[v_start..next];
                if is_non_int {
                    FieldValue::NumRaw(slice)
                } else {
                    FieldValue::IntRaw(slice)
                }
            }
            b'{' | b'[' => {
                let v_start = i;
                let next = validate_value_span(bytes, i, 1, limits, &mut tokens)?;
                i = next;
                FieldValue::Nested(&record[v_start..next])
            }
            _ => return Err(NdjsonError::new(ErrorKind::ExpectedValue, i, 0)),
        };

        visit(key, val);
        fields += 1;

        i = skip_ws(bytes, i);
        if i >= bytes.len() {
            return Err(NdjsonError::new(ErrorKind::UnexpectedEof, i, 0));
        }
        match bytes[i] {
            b',' => {
                i = skip_ws(bytes, i + 1);
            }
            b'}' => {
                bump_tokens(&mut tokens, limits.max_tokens, i)?;
                let tail = skip_ws(bytes, i + 1);
                if tail != bytes.len() {
                    return Err(NdjsonError::new(ErrorKind::TrailingGarbage, tail, 0));
                }
                return Ok(fields);
            }
            _ => return Err(NdjsonError::new(ErrorKind::ExpectedCommaOrEnd, i, 0)),
        }
    }
}

/// Strictly parses an RFC 8259 integer token into `i64` without ever going
/// through IEEE-754 `f64`.
///
/// Preserves exact precision across the full `i64::MIN..=i64::MAX` range
/// (including `> 2^53` values such as `9007199254740993` and `1e18` ETH wei).
/// `-0` yields `Ok(0)`. Rejects leading zeros, `+`, whitespace, decimal points,
/// exponents, and values outside `i64::MIN..=i64::MAX` (`ErrorKind::IntegerOverflow`).
pub fn safe_i64(raw: &str) -> Result<i64, NdjsonError> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() {
        return Err(NdjsonError::new(ErrorKind::InvalidNumber, 0, 0));
    }
    let (neg, digits) = if bytes[0] == b'-' {
        (true, &bytes[1..])
    } else {
        (false, bytes)
    };
    if digits.is_empty() {
        return Err(NdjsonError::new(ErrorKind::InvalidNumber, 0, 0));
    }
    if digits[0] == b'0' && digits.len() > 1 {
        if digits[1].is_ascii_digit() {
            return Err(NdjsonError::new(ErrorKind::LeadingZero, 0, 0));
        }
        return Err(NdjsonError::new(ErrorKind::InvalidNumber, 0, 0));
    }
    let mut acc: i64 = 0;
    for (idx, &b) in digits.iter().enumerate() {
        if !b.is_ascii_digit() {
            return Err(NdjsonError::new(
                ErrorKind::InvalidNumber,
                idx + usize::from(neg),
                0,
            ));
        }
        let d = i64::from(b - b'0');
        acc = acc
            .checked_mul(10)
            .ok_or(NdjsonError::new(ErrorKind::IntegerOverflow, 0, 0))?;
        acc = if neg {
            acc.checked_sub(d)
        } else {
            acc.checked_add(d)
        }
        .ok_or(NdjsonError::new(ErrorKind::IntegerOverflow, 0, 0))?;
    }
    Ok(acc)
}

/// Decodes a raw JSON string body (without surrounding quotes).
///
/// Returns [`Cow::Borrowed`] with zero heap allocation when no `\` escape is
/// present. Strictly rejects unescaped control characters (`0x00..=0x1F`),
/// unescaped `"`, invalid escapes, truncated `\uXXXX`, and lone/broken UTF-16
/// surrogates.
pub fn unescape_str<'a>(raw: &'a str) -> Result<Cow<'a, str>, NdjsonError> {
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            let mut out = String::with_capacity(raw.len());
            out.push_str(&raw[..i]);
            decode_escapes_from(raw, i, &mut out)?;
            return Ok(Cow::Owned(out));
        }
        if b < 0x20 {
            return Err(NdjsonError::new(ErrorKind::UnescapedControlChar(b), i, 0));
        }
        if b == b'"' {
            return Err(NdjsonError::new(ErrorKind::UnexpectedQuote, i, 0));
        }
        i += 1;
    }
    Ok(Cow::Borrowed(raw))
}

/// Appends the unescaped contents of a raw JSON string body into a reusable
/// caller-owned `String` buffer (zero per-record allocations across a stream).
///
/// On error, `out` is truncated back to its original length before returning.
pub fn unescape_into(raw: &str, out: &mut String) -> Result<(), NdjsonError> {
    let saved_len = out.len();
    let bytes = raw.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            out.push_str(&raw[..i]);
            if let Err(err) = decode_escapes_from(raw, i, out) {
                out.truncate(saved_len);
                return Err(err);
            }
            return Ok(());
        }
        if b < 0x20 {
            out.truncate(saved_len);
            return Err(NdjsonError::new(ErrorKind::UnescapedControlChar(b), i, 0));
        }
        if b == b'"' {
            out.truncate(saved_len);
            return Err(NdjsonError::new(ErrorKind::UnexpectedQuote, i, 0));
        }
        i += 1;
    }
    out.push_str(raw);
    Ok(())
}

fn decode_escapes_from(raw: &str, start: usize, out: &mut String) -> Result<(), NdjsonError> {
    let bytes = raw.as_bytes();
    let mut i = start;
    let mut run_start = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' {
            if run_start < i {
                out.push_str(&raw[run_start..i]);
            }
            if i + 1 >= bytes.len() {
                return Err(NdjsonError::new(ErrorKind::UnexpectedEof, i, 0));
            }
            match bytes[i + 1] {
                b'"' => {
                    out.push('"');
                    i += 2;
                }
                b'\\' => {
                    out.push('\\');
                    i += 2;
                }
                b'/' => {
                    out.push('/');
                    i += 2;
                }
                b'b' => {
                    out.push('\x08');
                    i += 2;
                }
                b'f' => {
                    out.push('\x0c');
                    i += 2;
                }
                b'n' => {
                    out.push('\n');
                    i += 2;
                }
                b'r' => {
                    out.push('\r');
                    i += 2;
                }
                b't' => {
                    out.push('\t');
                    i += 2;
                }
                b'u' => {
                    let unit = parse_hex4(bytes, i + 2)?;
                    if (0xDC00..=0xDFFF).contains(&unit) {
                        return Err(NdjsonError::new(ErrorKind::LoneSurrogate, i, 0));
                    }
                    let ch = if (0xD800..=0xDBFF).contains(&unit) {
                        if i + 12 > bytes.len() || bytes[i + 6] != b'\\' || bytes[i + 7] != b'u' {
                            return Err(NdjsonError::new(ErrorKind::LoneSurrogate, i, 0));
                        }
                        let lo = parse_hex4(bytes, i + 8)?;
                        if !(0xDC00..=0xDFFF).contains(&lo) {
                            return Err(NdjsonError::new(ErrorKind::LoneSurrogate, i + 6, 0));
                        }
                        let scalar =
                            0x10000 + ((u32::from(unit - 0xD800) << 10) | u32::from(lo - 0xDC00));
                        i += 12;
                        char::from_u32(scalar).ok_or(NdjsonError::new(
                            ErrorKind::LoneSurrogate,
                            i - 12,
                            0,
                        ))?
                    } else {
                        i += 6;
                        char::from_u32(u32::from(unit)).ok_or(NdjsonError::new(
                            ErrorKind::LoneSurrogate,
                            i - 6,
                            0,
                        ))?
                    };
                    out.push(ch);
                }
                _ => return Err(NdjsonError::new(ErrorKind::InvalidEscape, i, 0)),
            }
            run_start = i;
            continue;
        }
        if b < 0x20 {
            return Err(NdjsonError::new(ErrorKind::UnescapedControlChar(b), i, 0));
        }
        if b == b'"' {
            return Err(NdjsonError::new(ErrorKind::UnexpectedQuote, i, 0));
        }
        i += 1;
    }
    if run_start < bytes.len() {
        out.push_str(&raw[run_start..]);
    }
    Ok(())
}
