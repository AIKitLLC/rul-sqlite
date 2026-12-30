//! Zero-copy streaming cursors for NDJSON (`\n` / `\r\n`) and RFC 7464 JSON
//! Text Sequences (`\x1e <json> \n`).

use crate::parser::{for_each_flat_field, validate_record_str, FieldValue};
use crate::{ErrorKind, Limits, NdjsonError, LF, RFC7464_RS};

/// Zero-copy streaming reader and strict RFC 8259 validator for NDJSON streams.
///
/// Delimits records on `\n` (stripping a single preceding `\r` for CRLF) and
/// skips strictly empty lines (`\n`, `\r\n`). Whitespace-only non-empty lines
/// fail closed with [`ErrorKind::EmptyRecord`]. Once an error is returned, the
/// cursor halts fail-closed so subsequent calls return `Ok(None)`.
pub struct NdjsonReader<'a> {
    input: &'a [u8],
    pos: usize,
    record_index: usize,
    limits: Limits,
    halted: bool,
}

impl<'a> NdjsonReader<'a> {
    #[inline]
    pub const fn new(input: &'a [u8]) -> Self {
        Self::with_limits(input, Limits::DEFAULT)
    }

    #[inline]
    pub const fn with_limits(input: &'a [u8], limits: Limits) -> Self {
        Self {
            input,
            pos: 0,
            record_index: 0,
            limits,
            halted: false,
        }
    }

    #[inline]
    pub const fn limits(&self) -> Limits {
        self.limits
    }

    #[inline]
    pub const fn records_read(&self) -> usize {
        self.record_index
    }

    /// Extracts the next non-empty raw record slice (validating length and UTF-8),
    /// returning `(byte_offset, record_index, text)`.
    #[inline]
    fn next_raw_frame(&mut self) -> Result<Option<(usize, usize, &'a str)>, NdjsonError> {
        if self.halted {
            return Ok(None);
        }
        let len = self.input.len();
        while self.pos < len {
            let line_start = self.pos;
            let rel_nl = self.input[line_start..].iter().position(|&b| b == LF);
            let (raw_end, next_pos) = match rel_nl {
                Some(off) => (line_start + off, line_start + off + 1),
                None => (len, len),
            };
            self.pos = next_pos;

            let line_end = if raw_end > line_start && self.input[raw_end - 1] == b'\r' {
                raw_end - 1
            } else {
                raw_end
            };
            if line_end == line_start {
                continue;
            }
            let raw = &self.input[line_start..line_end];
            let idx = self.record_index;
            if raw.len() > self.limits.max_record_bytes {
                self.halted = true;
                return Err(NdjsonError::new(
                    ErrorKind::MaxRecordBytesExceeded,
                    line_start + self.limits.max_record_bytes,
                    idx,
                ));
            }
            let text = std::str::from_utf8(raw).map_err(|e| {
                self.halted = true;
                NdjsonError::new(ErrorKind::InvalidUtf8, line_start + e.valid_up_to(), idx)
            })?;
            return Ok(Some((line_start, idx, text)));
        }
        Ok(None)
    }

    /// Validates and returns the next JSON record without copying.
    pub fn next_record(&mut self) -> Result<Option<&'a str>, NdjsonError> {
        let Some((base, idx, text)) = self.next_raw_frame()? else {
            return Ok(None);
        };
        if let Err(err) = validate_record_str(text, self.limits) {
            self.halted = true;
            return Err(err.with_context(base, idx));
        }
        self.record_index += 1;
        Ok(Some(text))
    }

    /// Frames, UTF-8 validates, RFC 8259 validates, and visits top-level flat
    /// fields of the next object record in a single zero-copy pass.
    pub fn visit_next_object<F>(&mut self, visit: F) -> Result<Option<usize>, NdjsonError>
    where
        F: FnMut(&'a str, FieldValue<'a>),
    {
        let Some((base, idx, text)) = self.next_raw_frame()? else {
            return Ok(None);
        };
        match for_each_flat_field(text, self.limits, visit) {
            Ok(fields) => {
                self.record_index += 1;
                Ok(Some(fields))
            }
            Err(err) => {
                self.halted = true;
                Err(err.with_context(base, idx))
            }
        }
    }
}

impl<'a> Iterator for NdjsonReader<'a> {
    type Item = Result<&'a str, NdjsonError>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.next_record().transpose()
    }
}

/// Zero-copy streaming reader and strict validator for RFC 7464 JSON Text Sequences
/// (`*( %x1E JSON-text %x0A )`).
///
/// Enforces fail-closed framing:
/// - Every non-empty stream must begin with `0x1E` (`RS`).
/// - Every record frame must terminate with `0x0A` (`LF`) before the next `0x1E` or EOF.
/// - After stripping the single terminating `LF`, a residual trailing `LF` is rejected
///   with [`ErrorKind::UnstrippedTrailingLf`].
/// - Empty frames (`\x1e\n`, `\x1e\x1e`) are rejected.
/// - Embedded unescaped `0x1E` inside JSON strings is rejected as an unescaped control
///   byte (`0x1E`) or truncated frame missing `LF`.
/// - Once an error is returned, the cursor halts fail-closed.
pub struct Rfc7464Reader<'a> {
    input: &'a [u8],
    pos: usize,
    record_index: usize,
    limits: Limits,
    halted: bool,
}

impl<'a> Rfc7464Reader<'a> {
    #[inline]
    pub const fn new(input: &'a [u8]) -> Self {
        Self::with_limits(input, Limits::DEFAULT)
    }

    #[inline]
    pub const fn with_limits(input: &'a [u8], limits: Limits) -> Self {
        Self {
            input,
            pos: 0,
            record_index: 0,
            limits,
            halted: false,
        }
    }

    #[inline]
    pub const fn limits(&self) -> Limits {
        self.limits
    }

    #[inline]
    pub const fn records_read(&self) -> usize {
        self.record_index
    }

    #[inline]
    fn next_raw_frame(&mut self) -> Result<Option<(usize, usize, &'a str)>, NdjsonError> {
        if self.halted {
            return Ok(None);
        }
        let len = self.input.len();
        if self.pos >= len {
            return Ok(None);
        }
        let idx = self.record_index;
        if self.input[self.pos] != RFC7464_RS {
            self.halted = true;
            return Err(NdjsonError::new(
                ErrorKind::MissingRecordSeparator,
                self.pos,
                idx,
            ));
        }
        let body_start = self.pos + 1;
        let next_rs = self.input[body_start..]
            .iter()
            .position(|&b| b == RFC7464_RS)
            .map(|off| body_start + off)
            .unwrap_or(len);
        self.pos = next_rs;

        let frame = &self.input[body_start..next_rs];
        if frame.is_empty() {
            self.halted = true;
            return Err(NdjsonError::new(
                ErrorKind::MissingLineFeed,
                body_start,
                idx,
            ));
        }
        if frame[frame.len() - 1] != LF {
            self.halted = true;
            let kind = if next_rs < len {
                ErrorKind::EmbeddedRecordSeparator
            } else {
                ErrorKind::MissingLineFeed
            };
            return Err(NdjsonError::new(kind, next_rs, idx));
        }

        let body = &frame[..frame.len() - 1];
        if body.is_empty() {
            self.halted = true;
            return Err(NdjsonError::new(ErrorKind::EmptyRecord, body_start, idx));
        }
        if body[body.len() - 1] == LF {
            self.halted = true;
            return Err(NdjsonError::new(
                ErrorKind::UnstrippedTrailingLf,
                body_start + body.len() - 1,
                idx,
            ));
        }
        if body.len() > self.limits.max_record_bytes {
            self.halted = true;
            return Err(NdjsonError::new(
                ErrorKind::MaxRecordBytesExceeded,
                body_start + self.limits.max_record_bytes,
                idx,
            ));
        }
        let text = std::str::from_utf8(body).map_err(|e| {
            self.halted = true;
            NdjsonError::new(ErrorKind::InvalidUtf8, body_start + e.valid_up_to(), idx)
        })?;
        Ok(Some((body_start, idx, text)))
    }

    /// Validates and returns the next RFC 7464 JSON record (without leading `\x1e`
    /// or terminating `\n`) without copying.
    pub fn next_record(&mut self) -> Result<Option<&'a str>, NdjsonError> {
        let Some((base, idx, text)) = self.next_raw_frame()? else {
            return Ok(None);
        };
        if let Err(err) = validate_record_str(text, self.limits) {
            self.halted = true;
            return Err(err.with_context(base, idx));
        }
        self.record_index += 1;
        Ok(Some(text))
    }

    /// Frames, UTF-8 validates, RFC 8259 validates, and visits top-level flat
    /// fields of the next RFC 7464 object record in a single zero-copy pass.
    pub fn visit_next_object<F>(&mut self, visit: F) -> Result<Option<usize>, NdjsonError>
    where
        F: FnMut(&'a str, FieldValue<'a>),
    {
        let Some((base, idx, text)) = self.next_raw_frame()? else {
            return Ok(None);
        };
        match for_each_flat_field(text, self.limits, visit) {
            Ok(fields) => {
                self.record_index += 1;
                Ok(Some(fields))
            }
            Err(err) => {
                self.halted = true;
                Err(err.with_context(base, idx))
            }
        }
    }
}

impl<'a> Iterator for Rfc7464Reader<'a> {
    type Item = Result<&'a str, NdjsonError>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.next_record().transpose()
    }
}

/// Validates an entire NDJSON byte buffer with [`Limits::DEFAULT`], returning
/// the number of non-empty JSON records.
#[inline]
pub fn validate_ndjson(input: &[u8]) -> Result<usize, NdjsonError> {
    validate_ndjson_with_limits(input, Limits::DEFAULT)
}

/// Validates an entire NDJSON byte buffer with custom [`Limits`], returning
/// the number of non-empty JSON records.
pub fn validate_ndjson_with_limits(input: &[u8], limits: Limits) -> Result<usize, NdjsonError> {
    let mut reader = NdjsonReader::with_limits(input, limits);
    while reader.next_record()?.is_some() {}
    Ok(reader.records_read())
}

/// Validates an entire RFC 7464 JSON Text Sequence byte buffer with
/// [`Limits::DEFAULT`], returning the number of JSON records.
#[inline]
pub fn validate_rfc7464(input: &[u8]) -> Result<usize, NdjsonError> {
    validate_rfc7464_with_limits(input, Limits::DEFAULT)
}

/// Validates an entire RFC 7464 JSON Text Sequence byte buffer with custom
/// [`Limits`], returning the number of JSON records.
pub fn validate_rfc7464_with_limits(input: &[u8], limits: Limits) -> Result<usize, NdjsonError> {
    let mut reader = Rfc7464Reader::with_limits(input, limits);
    while reader.next_record()?.is_some() {}
    Ok(reader.records_read())
}
