//! `rulite-ndjson` — pure-Rust, zero-external-dependency, `#![forbid(unsafe_code)]`,
//! `wasm32-unknown-unknown`-safe streaming validator, zero-copy flat-object visitor,
//! lossless `>2^53` integer parser, and writer for NDJSON and RFC 7464 JSON Text
//! Sequences.
//!
//! Inspired by `alienlang/alien@914ab3b2` (zero-GC checked NDJSON + RFC 7464 `\x1e`
//! framing) and streaming ingest ergonomics from Polars/DuckDB/ClickHouse/ChromaDB:
//! - Strict RFC 8259 validation with iterative O(1)-register depth tracking up to
//!   depth 64 (zero recursion, zero heap allocation at default limits).
//! - Hard fail-closed bounds on nesting depth, record byte length, and token count.
//! - Rejects invalid UTF-8, unescaped control characters (`0x00..=0x1F`), trailing
//!   commas, invalid escapes, lone/broken UTF-16 surrogates, leading zeros, missing
//!   RFC 7464 `\x1e` (`RS`) / terminating `\n` (`LF`), unstripped trailing `LF`,
//!   empty RFC 7464 frames, truncation, and trailing garbage.
//! - Zero-copy [`for_each_flat_field`] visitor delivering [`FieldValue::IntRaw`]
//!   losslessly for integers outside IEEE-754 `f64`'s exact `[-2^53, 2^53]` range
//!   (and beyond `i64::MAX`), alongside [`safe_i64`] exact decimal parsing.
//! - Atomic fail-closed writers ([`write_record_ndjson`], [`write_record_rfc7464`])
//!   plus [`write_json_escaped_str`] escaping all control bytes (incl. `\x1e` -> `\u001e`).

#![forbid(unsafe_code)]

pub mod parser;
pub mod reader;
pub mod writer;

use std::fmt;

pub use parser::{
    for_each_flat_field, safe_i64, unescape_into, unescape_str, validate_record, FieldValue,
};
pub use reader::{
    validate_ndjson, validate_ndjson_with_limits, validate_rfc7464, validate_rfc7464_with_limits,
    NdjsonReader, Rfc7464Reader,
};
pub use writer::{write_json_escaped_str, write_record_ndjson, write_record_rfc7464};

/// ASCII Record Separator (`0x1E`) required before every RFC 7464 JSON Text Sequence record.
pub const RFC7464_RS: u8 = 0x1E;

/// ASCII Line Feed (`0x0A`) terminating NDJSON and RFC 7464 records.
pub const LF: u8 = 0x0A;

/// Default maximum container nesting depth (top-level scalar = 0, first `{`/`[` = 1).
pub const DEFAULT_MAX_DEPTH: usize = 64;

/// Default maximum byte length of a single record (excluding framing delimiters).
pub const DEFAULT_MAX_RECORD_BYTES: usize = 16 * 1024 * 1024;

/// Default maximum token count allowed inside a single record.
pub const DEFAULT_MAX_TOKENS: usize = 1_000_000;

/// Largest integer magnitude exactly representable in IEEE-754 `f64` (`2^53`).
pub const MAX_SAFE_F64_INT: i64 = 1_i64 << 53;

/// Hard per-record resource bounds enforced fail-closed during parsing and writing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Maximum nested container depth (`{` / `[`). `0` allows only top-level scalars.
    pub max_depth: usize,
    /// Maximum byte length of a single record (excluding framing `\x1e` / `\n` / `\r\n`).
    pub max_record_bytes: usize,
    /// Maximum structural/key/value tokens in a single record.
    pub max_tokens: usize,
}

impl Limits {
    /// Conservative default limits suitable for untrusted streaming ingest.
    pub const DEFAULT: Self = Self {
        max_depth: DEFAULT_MAX_DEPTH,
        max_record_bytes: DEFAULT_MAX_RECORD_BYTES,
        max_tokens: DEFAULT_MAX_TOKENS,
    };
}

impl Default for Limits {
    #[inline]
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Specific RFC 8259 / NDJSON / RFC 7464 validation or conversion failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    InvalidUtf8,
    UnexpectedEof,
    TrailingGarbage,
    UnescapedControlChar(u8),
    InvalidEscape,
    InvalidUnicodeEscape,
    LoneSurrogate,
    UnexpectedQuote,
    InvalidNumber,
    LeadingZero,
    TrailingComma,
    ExpectedColon,
    ExpectedCommaOrEnd,
    ExpectedValue,
    ExpectedKey,
    ExpectedObject,
    MaxDepthExceeded,
    MaxRecordBytesExceeded,
    MaxTokensExceeded,
    MissingRecordSeparator,
    MissingLineFeed,
    UnstrippedTrailingLf,
    EmbeddedRecordSeparator,
    EmptyRecord,
    IntegerOverflow,
}

/// Fail-closed error carrying the byte offset and 0-based record index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NdjsonError {
    pub kind: ErrorKind,
    pub offset: usize,
    pub record_index: usize,
}

impl NdjsonError {
    #[inline]
    pub const fn new(kind: ErrorKind, offset: usize, record_index: usize) -> Self {
        Self {
            kind,
            offset,
            record_index,
        }
    }

    #[inline]
    pub(crate) const fn with_context(self, base_offset: usize, record_index: usize) -> Self {
        Self {
            kind: self.kind,
            offset: base_offset.saturating_add(self.offset),
            record_index,
        }
    }
}

impl fmt::Display for NdjsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "ndjson error at record {} byte {}: ",
            self.record_index, self.offset
        )?;
        match self.kind {
            ErrorKind::InvalidUtf8 => f.write_str("invalid UTF-8"),
            ErrorKind::UnexpectedEof => f.write_str("unexpected end of input"),
            ErrorKind::TrailingGarbage => f.write_str("trailing bytes after JSON value"),
            ErrorKind::UnescapedControlChar(b) => {
                write!(f, "unescaped control character 0x{b:02x}")
            }
            ErrorKind::InvalidEscape => f.write_str("invalid backslash escape"),
            ErrorKind::InvalidUnicodeEscape => f.write_str("invalid \\uXXXX escape"),
            ErrorKind::LoneSurrogate => f.write_str("lone or broken UTF-16 surrogate escape"),
            ErrorKind::UnexpectedQuote => f.write_str("unescaped quote inside raw string body"),
            ErrorKind::InvalidNumber => f.write_str("invalid RFC 8259 number"),
            ErrorKind::LeadingZero => f.write_str("leading zero in RFC 8259 number"),
            ErrorKind::TrailingComma => f.write_str("trailing comma"),
            ErrorKind::ExpectedColon => f.write_str("expected ':' after object key"),
            ErrorKind::ExpectedCommaOrEnd => f.write_str("expected ',' or closing delimiter"),
            ErrorKind::ExpectedValue => f.write_str("expected JSON value"),
            ErrorKind::ExpectedKey => f.write_str("expected JSON object string key"),
            ErrorKind::ExpectedObject => f.write_str("expected top-level JSON object"),
            ErrorKind::MaxDepthExceeded => f.write_str("maximum nesting depth exceeded"),
            ErrorKind::MaxRecordBytesExceeded => f.write_str("maximum record byte length exceeded"),
            ErrorKind::MaxTokensExceeded => f.write_str("maximum token count exceeded"),
            ErrorKind::MissingRecordSeparator => {
                f.write_str("missing RFC 7464 record separator (0x1e)")
            }
            ErrorKind::MissingLineFeed => {
                f.write_str("missing terminating RFC 7464 line feed (0x0a)")
            }
            ErrorKind::UnstrippedTrailingLf => {
                f.write_str("unstripped trailing line feed (0x0a) in RFC 7464 record")
            }
            ErrorKind::EmbeddedRecordSeparator => {
                f.write_str("embedded RFC 7464 record separator (0x1e)")
            }
            ErrorKind::EmptyRecord => f.write_str("empty record"),
            ErrorKind::IntegerOverflow => f.write_str("integer overflows i64 range"),
        }
    }
}

impl std::error::Error for NdjsonError {}
