//! Dictionary-encoded `String`, `UUID`, and multi-value `Tag` metadata
//! filters for `rulite-vec` (issue #370).
//!
//! Single-value `String` and `UUID` columns persist in `rulite-store` as native
//! `ColKind::Text` columns (`rulite_columns::Dictionary` + exact integer `u32`
//! codes in `.col` files, zero-copy mmap-able via `MmapColumn::Text`). For fast
//! cache-resident pre-filtering, [`DictCodeIndex`] caches the codes as packed
//! `u32` (`4 B/row` — half the footprint of `f64`).
//!
//! Multi-value `Tag` columns persist in an optional companion table
//! `vectag_<l2|cos>_<name>` sharing the exact same atomic `commit_tables` epoch,
//! with tags dictionary-encoded via `rulite_columns::Dictionary` (`u32` codes).
//! [`TagPostingIndex`] builds sorted, deduplicated posting lists per `u32` tag
//! code for zero-allocation `HasTag` / `HasAllTags` / `HasAnyTag` evaluation.
//!
//! ## Mapping SQL `WHERE` clauses (`rulite-sql`) and Rul predicates
//!
//! - `meta_num <op> <literal>` -> [`super::MetaFilter`] (evaluated via Rul
//!   `CAP_NONE` mask program on search / zero-alloc scan on hot path).
//! - `org_id = 'acme'` / `agent_id = '<uuid>'` -> [`DictFilter::Eq`] (resolved
//!   per segment via `Dictionary::code`; missing value short-circuits to empty;
//!   `UUID` values are validated and lowercased to canonical hyphenated form).
//! - `project_id IN ('p1', 'p2')` -> [`DictFilter::In`].
//! - `tag_col CONTAINS 't'` -> [`DictFilter::HasTag`].
//! - `tag_col CONTAINS ALL ('t1', 't2')` -> [`DictFilter::HasAllTags`].
//! - `tag_col CONTAINS ANY ('t1', 't2')` -> [`DictFilter::HasAnyTag`].
//! - Conjunctions (`AND`) pass all predicates in one slice; every predicate
//!   is evaluated and intersected BEFORE vector distance scoring.

use rulite_columns::{Dictionary, TextColumn};

/// Logical metadata column kind for dictionary-encoded vector metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DictMetaKind {
    /// Exact UTF-8 single string per row (empty string and Unicode allowed).
    String,
    /// RFC-4122/9562 UUID (36-char hyphenated or 32-char hex), stored canonicalized
    /// as lowercase `xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`.
    Uuid,
    /// Multi-value set of deduplicated non-empty UTF-8 tag strings per row.
    Tag,
}

/// Numeric schema code persisted in `vecschema_<l2|cos>_<name>` so column kinds
/// survive reopen even on empty collections without altering `MANIFEST` format.
pub const META_KIND_F64: f64 = 0.0;
pub const META_KIND_STRING: f64 = 1.0;
pub const META_KIND_UUID: f64 = 2.0;
pub const META_KIND_TAG: f64 = 3.0;

#[inline]
pub fn encode_dict_meta_kind(kind: DictMetaKind) -> f64 {
    match kind {
        DictMetaKind::String => META_KIND_STRING,
        DictMetaKind::Uuid => META_KIND_UUID,
        DictMetaKind::Tag => META_KIND_TAG,
    }
}

#[inline]
pub fn decode_dict_meta_kind(code: f64) -> Option<DictMetaKind> {
    if code == META_KIND_STRING {
        Some(DictMetaKind::String)
    } else if code == META_KIND_UUID {
        Some(DictMetaKind::Uuid)
    } else if code == META_KIND_TAG {
        Some(DictMetaKind::Tag)
    } else {
        None
    }
}

/// Declaration of one dictionary-encoded metadata column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DictMetaSpec {
    pub name: String,
    pub kind: DictMetaKind,
}

impl DictMetaSpec {
    pub fn string(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            kind: DictMetaKind::String,
        }
    }

    pub fn uuid(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            kind: DictMetaKind::Uuid,
        }
    }

    pub fn tag(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            kind: DictMetaKind::Tag,
        }
    }
}

/// Filter predicate over dictionary-encoded `String`, `UUID`, or `Tag` columns.
/// Multiple filters are ANDed together with any numeric [`super::MetaFilter`]s.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DictFilter {
    /// Exact equality on a single-value `String` or canonicalized `UUID` column.
    Eq { column: String, value: String },
    /// Set membership (`IN`) on a single-value `String` or canonicalized `UUID` column.
    In { column: String, values: Vec<String> },
    /// Row's `Tag` set contains `tag`.
    HasTag { column: String, tag: String },
    /// Row's `Tag` set contains every tag in `tags` (AND). Empty `tags` matches all live rows.
    HasAllTags { column: String, tags: Vec<String> },
    /// Row's `Tag` set contains at least one tag in `tags` (OR). Empty `tags` matches no rows.
    HasAnyTag { column: String, tags: Vec<String> },
}

impl DictFilter {
    pub fn eq(column: impl Into<String>, value: impl Into<String>) -> Self {
        Self::Eq {
            column: column.into(),
            value: value.into(),
        }
    }

    pub fn in_set(
        column: impl Into<String>,
        values: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self::In {
            column: column.into(),
            values: values.into_iter().map(Into::into).collect(),
        }
    }

    pub fn has_tag(column: impl Into<String>, tag: impl Into<String>) -> Self {
        Self::HasTag {
            column: column.into(),
            tag: tag.into(),
        }
    }

    pub fn has_all_tags(
        column: impl Into<String>,
        tags: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self::HasAllTags {
            column: column.into(),
            tags: tags.into_iter().map(Into::into).collect(),
        }
    }

    pub fn has_any_tags(
        column: impl Into<String>,
        tags: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self::HasAnyTag {
            column: column.into(),
            tags: tags.into_iter().map(Into::into).collect(),
        }
    }

    pub fn column(&self) -> &str {
        match self {
            Self::Eq { column, .. }
            | Self::In { column, .. }
            | Self::HasTag { column, .. }
            | Self::HasAllTags { column, .. }
            | Self::HasAnyTag { column, .. } => column,
        }
    }
}

/// Validate and canonicalize a UUID string (either 36-char hyphenated
/// `8-4-4-4-12` or 32-char bare hex) to lowercase hyphenated form.
pub fn canonicalize_uuid(raw: &str) -> std::result::Result<String, String> {
    let bytes = raw.as_bytes();
    let hex_buf: [u8; 32] = match bytes.len() {
        36 => {
            if bytes[8] != b'-' || bytes[13] != b'-' || bytes[18] != b'-' || bytes[23] != b'-' {
                return Err(format!("invalid UUID {raw:?}: misplaced hyphens"));
            }
            let mut tmp = [0u8; 32];
            let mut j = 0usize;
            for (i, &b) in bytes.iter().enumerate() {
                if matches!(i, 8 | 13 | 18 | 23) {
                    continue;
                }
                if !b.is_ascii_hexdigit() {
                    return Err(format!("invalid UUID {raw:?}: non-hex character"));
                }
                tmp[j] = b.to_ascii_lowercase();
                j += 1;
            }
            tmp
        }
        32 => {
            let mut tmp = [0u8; 32];
            for (i, &b) in bytes.iter().enumerate() {
                if !b.is_ascii_hexdigit() {
                    return Err(format!("invalid UUID {raw:?}: non-hex character"));
                }
                tmp[i] = b.to_ascii_lowercase();
            }
            tmp
        }
        _ => {
            return Err(format!(
                "invalid UUID {raw:?}: expected 36 hyphenated or 32 hex chars, got {}",
                bytes.len()
            ));
        }
    };
    let mut out = String::with_capacity(36);
    out.push_str(std::str::from_utf8(&hex_buf[0..8]).expect("ascii hex"));
    out.push('-');
    out.push_str(std::str::from_utf8(&hex_buf[8..12]).expect("ascii hex"));
    out.push('-');
    out.push_str(std::str::from_utf8(&hex_buf[12..16]).expect("ascii hex"));
    out.push('-');
    out.push_str(std::str::from_utf8(&hex_buf[16..20]).expect("ascii hex"));
    out.push('-');
    out.push_str(std::str::from_utf8(&hex_buf[20..32]).expect("ascii hex"));
    Ok(out)
}

/// Validate a single-value metadata string against its declared [`DictMetaKind`].
pub fn normalize_dict_value(kind: DictMetaKind, raw: &str) -> std::result::Result<String, String> {
    match kind {
        DictMetaKind::String => Ok(raw.to_string()),
        DictMetaKind::Uuid => canonicalize_uuid(raw),
        DictMetaKind::Tag => Err("Tag column requires a tag list, not a single string".into()),
    }
}

/// Validate, sort, and deduplicate one row's tag values. Empty tags are rejected.
pub fn normalize_tags(tags: &[String]) -> std::result::Result<Vec<String>, String> {
    let mut out = Vec::with_capacity(tags.len());
    for t in tags {
        if t.is_empty() {
            return Err("tag value must not be empty".into());
        }
        out.push(t.clone());
    }
    out.sort();
    out.dedup();
    Ok(out)
}

#[inline]
fn is_tombstoned(tomb_bits: Option<&[u64]>, row: usize) -> bool {
    match tomb_bits {
        None => false,
        Some(tb) => (tb.get(row >> 6).copied().unwrap_or(0) >> (row & 63)) & 1 != 0,
    }
}

#[inline]
pub(crate) fn f64_to_dict_code(c: f64) -> Option<u32> {
    if c.is_finite() && c >= 0.0 && c <= u32::MAX as f64 && c.fract() == 0.0 {
        Some(c as u32)
    } else {
        None
    }
}

/// Packed `u32` dictionary-code view over one `ColKind::Text` metadata column
/// (`4 B/row`, backed by `rulite_columns::Dictionary`).
pub struct DictCodeIndex {
    dict: Dictionary,
    codes_u32: Vec<u32>,
}

impl DictCodeIndex {
    /// Build a compact `u32` code cache from a `rulite-columns` dictionary and
    /// its persisted `f64` code slice. Corrupt/non-integer/out-of-range codes
    /// map to the `u32::MAX` sentinel so they never alias entry `0` or panic.
    pub fn from_parts(dict: &Dictionary, codes: &[f64]) -> Self {
        let mut codes_u32 = Vec::with_capacity(codes.len());
        for &c in codes {
            codes_u32.push(f64_to_dict_code(c).unwrap_or(u32::MAX));
        }
        Self {
            dict: dict.clone(),
            codes_u32,
        }
    }

    /// Build a compact `u32` code cache directly from a [`TextColumn`].
    pub fn from_text_column(col: &TextColumn) -> Self {
        Self::from_parts(&col.dict, &col.codes)
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.codes_u32.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.codes_u32.is_empty()
    }

    #[inline]
    pub fn dict(&self) -> &Dictionary {
        &self.dict
    }

    #[inline]
    pub fn codes_u32(&self) -> &[u32] {
        &self.codes_u32
    }

    #[inline]
    pub fn code_of(&self, value: &str) -> Option<u32> {
        self.dict.code(value)
    }

    #[inline]
    pub fn value_at(&self, row: usize) -> Option<&str> {
        self.codes_u32.get(row).and_then(|&c| self.dict.value(c))
    }

    /// Approximate heap footprint of the cached dictionary and packed `u32` codes.
    pub fn heap_bytes(&self) -> usize {
        let dict_bytes: usize = self
            .dict
            .values()
            .iter()
            .map(|s| s.len() + std::mem::size_of::<String>() + 16)
            .sum();
        dict_bytes + self.codes_u32.len() * std::mem::size_of::<u32>()
    }

    /// Tight linear `u32` equality scan writing live matching rows into `out`
    /// (zero allocations when `out` is pre-sized).
    pub fn eval_eq_into(&self, code: u32, tomb_bits: Option<&[u64]>, out: &mut Vec<u32>) {
        out.clear();
        if code as usize >= self.dict.len() {
            return;
        }
        match tomb_bits {
            None => {
                for (r, &c) in self.codes_u32.iter().enumerate() {
                    if c == code {
                        out.push(r as u32);
                    }
                }
            }
            Some(tb) => {
                for (r, &c) in self.codes_u32.iter().enumerate() {
                    if c == code && !is_tombstoned(Some(tb), r) {
                        out.push(r as u32);
                    }
                }
            }
        }
    }

    /// Filter an already-sorted candidate slice in place to rows matching `code`.
    pub fn eval_eq_retain(&self, code: u32, cand: &mut Vec<u32>) {
        if code as usize >= self.dict.len() {
            cand.clear();
            return;
        }
        let codes = &self.codes_u32;
        cand.retain(|&r| codes[r as usize] == code);
    }

    /// Evaluate `code IN codes` writing live matching rows into `out`.
    pub fn eval_in_into(
        &self,
        target_codes: &[u32],
        tomb_bits: Option<&[u64]>,
        out: &mut Vec<u32>,
    ) {
        out.clear();
        let max_code = self.dict.len();
        if target_codes.is_empty() || max_code == 0 {
            return;
        }
        if target_codes.len() == 1 {
            self.eval_eq_into(target_codes[0], tomb_bits, out);
            return;
        }
        if target_codes.len() <= 8 {
            for (r, &c) in self.codes_u32.iter().enumerate() {
                if (c as usize) < max_code
                    && !is_tombstoned(tomb_bits, r)
                    && target_codes.contains(&c)
                {
                    out.push(r as u32);
                }
            }
            return;
        }
        if max_code <= 1024 {
            let mut bits = [0u64; 16];
            for &tc in target_codes {
                let idx = tc as usize;
                if idx < max_code {
                    bits[idx >> 6] |= 1u64 << (idx & 63);
                }
            }
            for (r, &c) in self.codes_u32.iter().enumerate() {
                let ci = c as usize;
                if ci < max_code
                    && !is_tombstoned(tomb_bits, r)
                    && (bits[ci >> 6] & (1u64 << (ci & 63))) != 0
                {
                    out.push(r as u32);
                }
            }
            return;
        }
        let mut bits = vec![0u64; max_code.div_ceil(64)];
        for &tc in target_codes {
            let idx = tc as usize;
            if idx < max_code {
                bits[idx >> 6] |= 1u64 << (idx & 63);
            }
        }
        for (r, &c) in self.codes_u32.iter().enumerate() {
            let ci = c as usize;
            if ci < max_code
                && !is_tombstoned(tomb_bits, r)
                && (bits[ci >> 6] & (1u64 << (ci & 63))) != 0
            {
                out.push(r as u32);
            }
        }
    }

    /// Filter sorted candidate rows in place to those whose code is in `target_codes`.
    pub fn eval_in_retain(&self, target_codes: &[u32], cand: &mut Vec<u32>) {
        let max_code = self.dict.len();
        if target_codes.is_empty() || max_code == 0 {
            cand.clear();
            return;
        }
        if target_codes.len() == 1 {
            self.eval_eq_retain(target_codes[0], cand);
            return;
        }
        let codes = &self.codes_u32;
        if target_codes.len() <= 8 {
            cand.retain(|&r| {
                let c = codes[r as usize];
                (c as usize) < max_code && target_codes.contains(&c)
            });
            return;
        }
        if max_code <= 1024 {
            let mut bits = [0u64; 16];
            for &tc in target_codes {
                let idx = tc as usize;
                if idx < max_code {
                    bits[idx >> 6] |= 1u64 << (idx & 63);
                }
            }
            cand.retain(|&r| {
                let ci = codes[r as usize] as usize;
                ci < max_code && (bits[ci >> 6] & (1u64 << (ci & 63))) != 0
            });
            return;
        }
        let mut bits = vec![0u64; max_code.div_ceil(64)];
        for &tc in target_codes {
            let idx = tc as usize;
            if idx < max_code {
                bits[idx >> 6] |= 1u64 << (idx & 63);
            }
        }
        cand.retain(|&r| {
            let ci = codes[r as usize] as usize;
            ci < max_code && (bits[ci >> 6] & (1u64 << (ci & 63))) != 0
        });
    }
}

/// Inverted posting index over one multi-value `Tag` column, backed by
/// `rulite_columns::Dictionary` (`u32` tag codes).
pub struct TagPostingIndex {
    dict: Dictionary,
    postings: Vec<Vec<u32>>,
    n_rows: usize,
}

impl TagPostingIndex {
    /// Build a posting index from `(segment_row, tag_str)` pairs.
    pub fn from_pairs(n_rows: usize, pairs: impl IntoIterator<Item = (u32, String)>) -> Self {
        let mut dict = Dictionary::new();
        let mut postings: Vec<Vec<u32>> = Vec::new();
        for (row, tag) in pairs {
            if row as usize >= n_rows {
                continue;
            }
            let code = dict.intern(&tag) as usize;
            if code == postings.len() {
                postings.push(Vec::new());
            }
            postings[code].push(row);
        }
        for p in &mut postings {
            p.sort_unstable();
            p.dedup();
        }
        Self {
            dict,
            postings,
            n_rows,
        }
    }

    /// Build a posting index from per-row tag lists (`per_row.len() == n_rows`).
    pub fn from_rows(per_row: &[Vec<String>]) -> Self {
        let mut pairs = Vec::new();
        for (r, tags) in per_row.iter().enumerate() {
            for t in tags {
                pairs.push((r as u32, t.clone()));
            }
        }
        Self::from_pairs(per_row.len(), pairs)
    }

    #[inline]
    pub fn n_rows(&self) -> usize {
        self.n_rows
    }

    #[inline]
    pub fn dict(&self) -> &Dictionary {
        &self.dict
    }

    #[inline]
    pub fn tag_code(&self, tag: &str) -> Option<u32> {
        self.dict.code(tag)
    }

    #[inline]
    pub fn posting(&self, code: u32) -> &[u32] {
        self.postings
            .get(code as usize)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// Approximate heap footprint of the tag dictionary and posting lists.
    pub fn heap_bytes(&self) -> usize {
        let dict_bytes: usize = self
            .dict
            .values()
            .iter()
            .map(|s| s.len() + std::mem::size_of::<String>() + 16)
            .sum();
        let post_bytes: usize = self
            .postings
            .iter()
            .map(|p| p.len() * std::mem::size_of::<u32>() + std::mem::size_of::<Vec<u32>>())
            .sum();
        dict_bytes + post_bytes
    }

    /// Evaluate `HasTag` into `out` (zero allocations when `out` is pre-sized).
    pub fn eval_has_tag_into(&self, tag: &str, tomb_bits: Option<&[u64]>, out: &mut Vec<u32>) {
        out.clear();
        let Some(code) = self.dict.code(tag) else {
            return;
        };
        let list = &self.postings[code as usize];
        match tomb_bits {
            None => out.extend_from_slice(list),
            Some(tb) => {
                for &r in list {
                    if !is_tombstoned(Some(tb), r as usize) {
                        out.push(r);
                    }
                }
            }
        }
    }

    /// Evaluate `HasAllTags` (AND) into `out`, intersecting shortest posting first.
    pub fn eval_has_all_into(
        &self,
        tags: &[String],
        tomb_bits: Option<&[u64]>,
        out: &mut Vec<u32>,
    ) {
        out.clear();
        if tags.is_empty() {
            for r in 0..self.n_rows {
                if !is_tombstoned(tomb_bits, r) {
                    out.push(r as u32);
                }
            }
            return;
        }
        if tags.len() == 1 {
            self.eval_has_tag_into(&tags[0], tomb_bits, out);
            return;
        }
        let mut lists: Vec<&[u32]> = Vec::with_capacity(tags.len());
        for t in tags {
            let Some(code) = self.dict.code(t) else {
                return;
            };
            lists.push(&self.postings[code as usize]);
        }
        lists.sort_unstable_by_key(|l| l.len());
        match tomb_bits {
            None => out.extend_from_slice(lists[0]),
            Some(tb) => {
                for &r in lists[0] {
                    if !is_tombstoned(Some(tb), r as usize) {
                        out.push(r);
                    }
                }
            }
        }
        for &list in &lists[1..] {
            if out.is_empty() {
                return;
            }
            intersect_sorted_in_place(out, list);
        }
    }

    /// Evaluate `HasAnyTag` (OR) into `out` as strictly ascending deduplicated rows.
    pub fn eval_has_any_into(
        &self,
        tags: &[String],
        tomb_bits: Option<&[u64]>,
        out: &mut Vec<u32>,
        scratch: &mut Vec<u32>,
    ) {
        out.clear();
        if tags.is_empty() {
            return;
        }
        if tags.len() == 1 {
            self.eval_has_tag_into(&tags[0], tomb_bits, out);
            return;
        }
        let mut lists: Vec<&[u32]> = Vec::with_capacity(tags.len());
        for t in tags {
            if let Some(code) = self.dict.code(t) {
                let p = &self.postings[code as usize];
                if !p.is_empty() {
                    lists.push(p);
                }
            }
        }
        if lists.is_empty() {
            return;
        }
        if lists.len() == 1 {
            match tomb_bits {
                None => out.extend_from_slice(lists[0]),
                Some(tb) => {
                    for &r in lists[0] {
                        if !is_tombstoned(Some(tb), r as usize) {
                            out.push(r);
                        }
                    }
                }
            }
            return;
        }
        if lists.len() == 2 {
            merge_union_into(lists[0], lists[1], tomb_bits, out);
            return;
        }
        union_sorted_lists_into(&mut lists, tomb_bits, out, scratch);
    }

    /// Retain in sorted `cand` only rows that contain `tag`.
    pub fn retain_has_tag(&self, tag: &str, cand: &mut Vec<u32>) {
        let Some(code) = self.dict.code(tag) else {
            cand.clear();
            return;
        };
        intersect_sorted_in_place(cand, &self.postings[code as usize]);
    }

    /// Retain in sorted `cand` only rows that contain ALL `tags`.
    pub fn retain_has_all(&self, tags: &[String], cand: &mut Vec<u32>) {
        if tags.is_empty() || cand.is_empty() {
            return;
        }
        if tags.len() == 1 {
            self.retain_has_tag(&tags[0], cand);
            return;
        }
        let mut lists: Vec<&[u32]> = Vec::with_capacity(tags.len());
        for t in tags {
            let Some(code) = self.dict.code(t) else {
                cand.clear();
                return;
            };
            lists.push(&self.postings[code as usize]);
        }
        lists.sort_unstable_by_key(|l| l.len());
        for list in lists {
            if cand.is_empty() {
                return;
            }
            intersect_sorted_in_place(cand, list);
        }
    }

    /// Retain in sorted `cand` only rows that contain ANY tag in `tags`.
    pub fn retain_has_any(&self, tags: &[String], cand: &mut Vec<u32>, scratch: &mut Vec<u32>) {
        if cand.is_empty() {
            return;
        }
        if tags.is_empty() {
            cand.clear();
            return;
        }
        let mut lists: Vec<&[u32]> = Vec::with_capacity(tags.len());
        for t in tags {
            if let Some(code) = self.dict.code(t) {
                let p = &self.postings[code as usize];
                if !p.is_empty() {
                    lists.push(p);
                }
            }
        }
        if lists.is_empty() {
            cand.clear();
            return;
        }
        if lists.len() == 1 {
            intersect_sorted_in_place(cand, lists[0]);
            return;
        }
        if lists.len() == 2 {
            merge_union_into(lists[0], lists[1], None, scratch);
            intersect_sorted_in_place(cand, scratch);
            return;
        }
        let mut tmp = Vec::new();
        union_sorted_lists_into(&mut lists, None, scratch, &mut tmp);
        intersect_sorted_in_place(cand, scratch);
    }
}

/// Union 3+ sorted posting lists into `out` via pairwise bottom-up merging (`O(sum(|L|) log T)`).
fn union_sorted_lists_into(
    lists: &mut [&[u32]],
    tomb_bits: Option<&[u64]>,
    out: &mut Vec<u32>,
    scratch: &mut Vec<u32>,
) {
    lists.sort_unstable_by_key(|l| l.len());
    let mut owned: Vec<Vec<u32>> = Vec::with_capacity(lists.len().div_ceil(2));
    let mut i = 0;
    while i + 1 < lists.len() {
        let mut merged = Vec::with_capacity(lists[i].len() + lists[i + 1].len());
        merge_union_into(lists[i], lists[i + 1], tomb_bits, &mut merged);
        owned.push(merged);
        i += 2;
    }
    if i < lists.len() {
        scratch.clear();
        match tomb_bits {
            None => scratch.extend_from_slice(lists[i]),
            Some(tb) => {
                for &r in lists[i] {
                    if !is_tombstoned(Some(tb), r as usize) {
                        scratch.push(r);
                    }
                }
            }
        }
        owned.push(std::mem::take(scratch));
    }
    while owned.len() > 2 {
        let mut next: Vec<Vec<u32>> = Vec::with_capacity(owned.len().div_ceil(2));
        let mut it = owned.into_iter();
        while let Some(a) = it.next() {
            if let Some(b) = it.next() {
                scratch.clear();
                merge_union_into(&a, &b, None, scratch);
                let merged = std::mem::take(scratch);
                next.push(merged);
                // Reuse `a`'s allocation if no longer needed (avoid extra heap alloc).
                *scratch = a;
            } else {
                next.push(a);
            }
        }
        owned = next;
    }
    debug_assert_eq!(owned.len(), 2);
    merge_union_into(&owned[0], &owned[1], None, out);
}

/// Filter strictly-ascending `cand` in place to elements also in strictly-ascending `posting`.
/// Switches between two-pointer scan and galloping binary search based on density.
pub fn intersect_sorted_in_place(cand: &mut Vec<u32>, posting: &[u32]) {
    if cand.is_empty() || posting.is_empty() {
        cand.clear();
        return;
    }
    let mut write = 0usize;
    if cand.len().saturating_mul(8) >= posting.len() {
        let (mut i, mut j) = (0usize, 0usize);
        while i < cand.len() && j < posting.len() {
            let a = cand[i];
            let b = posting[j];
            match a.cmp(&b) {
                std::cmp::Ordering::Less => i += 1,
                std::cmp::Ordering::Greater => j += 1,
                std::cmp::Ordering::Equal => {
                    cand[write] = a;
                    write += 1;
                    i += 1;
                    j += 1;
                }
            }
        }
    } else {
        let mut lo = 0usize;
        for i in 0..cand.len() {
            let target = cand[i];
            if lo >= posting.len() {
                break;
            }
            if posting[lo] < target {
                let mut step = 1usize;
                let mut base = lo + 1;
                while step < posting.len().saturating_sub(base) && posting[base + step] < target {
                    base += step;
                    step <<= 1;
                }
                let hi = (base + step).min(posting.len());
                lo = base + posting[base..hi].partition_point(|&x| x < target);
                if lo >= posting.len() {
                    break;
                }
            }
            if posting[lo] == target {
                cand[write] = target;
                write += 1;
                lo += 1;
            }
        }
    }
    cand.truncate(write);
}

fn merge_union_into(a: &[u32], b: &[u32], tomb_bits: Option<&[u64]>, out: &mut Vec<u32>) {
    out.clear();
    let (mut i, mut j) = (0usize, 0usize);
    match tomb_bits {
        None => {
            while i < a.len() && j < b.len() {
                let val = match a[i].cmp(&b[j]) {
                    std::cmp::Ordering::Less => {
                        let v = a[i];
                        i += 1;
                        v
                    }
                    std::cmp::Ordering::Greater => {
                        let v = b[j];
                        j += 1;
                        v
                    }
                    std::cmp::Ordering::Equal => {
                        let v = a[i];
                        i += 1;
                        j += 1;
                        v
                    }
                };
                out.push(val);
            }
            out.extend_from_slice(&a[i..]);
            out.extend_from_slice(&b[j..]);
        }
        Some(tb) => {
            while i < a.len() && j < b.len() {
                let val = match a[i].cmp(&b[j]) {
                    std::cmp::Ordering::Less => {
                        let v = a[i];
                        i += 1;
                        v
                    }
                    std::cmp::Ordering::Greater => {
                        let v = b[j];
                        j += 1;
                        v
                    }
                    std::cmp::Ordering::Equal => {
                        let v = a[i];
                        i += 1;
                        j += 1;
                        v
                    }
                };
                if !is_tombstoned(Some(tb), val as usize) {
                    out.push(val);
                }
            }
            for &v in &a[i..] {
                if !is_tombstoned(Some(tb), v as usize) {
                    out.push(v);
                }
            }
            for &v in &b[j..] {
                if !is_tombstoned(Some(tb), v as usize) {
                    out.push(v);
                }
            }
        }
    }
}

/// Per-segment dictionary metadata cache for both single-value (`String`/`UUID`)
/// packed `u32` code columns and multi-value (`Tag`) inverted posting lists.
#[derive(Default)]
pub struct SegmentDictCache {
    pub dict_cols: Vec<(String, DictMetaKind, DictCodeIndex)>,
    pub tag_cols: Vec<(String, TagPostingIndex)>,
}

impl SegmentDictCache {
    pub fn find_dict(&self, name: &str) -> Option<(DictMetaKind, &DictCodeIndex)> {
        self.dict_cols
            .iter()
            .find(|(n, _, _)| n == name)
            .map(|(_, k, idx)| (*k, idx))
    }

    pub fn find_tag(&self, name: &str) -> Option<&TagPostingIndex> {
        self.tag_cols
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, idx)| idx)
    }

    pub fn heap_bytes(&self) -> usize {
        self.dict_cols
            .iter()
            .map(|(_, _, idx)| idx.heap_bytes())
            .sum::<usize>()
            + self
                .tag_cols
                .iter()
                .map(|(_, idx)| idx.heap_bytes())
                .sum::<usize>()
    }

    /// Evaluate all `filters` (ANDed together) over this segment into strictly
    /// ascending, deduplicated, tombstone-free `out_rows`.
    pub fn eval_filters_into(
        &self,
        filters: &[DictFilter],
        tomb_bits: Option<&[u64]>,
        out_rows: &mut Vec<u32>,
        scratch: &mut Vec<u32>,
    ) -> std::result::Result<(), String> {
        out_rows.clear();
        if filters.is_empty() {
            return Ok(());
        }
        // Seed `out_rows` from the first filter, then intersect any remaining filters in place.
        match &filters[0] {
            DictFilter::Eq { column, value } => {
                let (kind, idx) = self
                    .find_dict(column)
                    .ok_or_else(|| format!("unknown dict metadata column {column:?}"))?;
                let norm = normalize_dict_value(kind, value)?;
                if let Some(code) = idx.code_of(&norm) {
                    idx.eval_eq_into(code, tomb_bits, out_rows);
                }
            }
            DictFilter::In { column, values } => {
                let (kind, idx) = self
                    .find_dict(column)
                    .ok_or_else(|| format!("unknown dict metadata column {column:?}"))?;
                let mut codes = Vec::with_capacity(values.len());
                for v in values {
                    let norm = normalize_dict_value(kind, v)?;
                    if let Some(code) = idx.code_of(&norm) {
                        codes.push(code);
                    }
                }
                codes.sort_unstable();
                codes.dedup();
                idx.eval_in_into(&codes, tomb_bits, out_rows);
            }
            DictFilter::HasTag { column, tag } => {
                let idx = self
                    .find_tag(column)
                    .ok_or_else(|| format!("unknown tag metadata column {column:?}"))?;
                idx.eval_has_tag_into(tag, tomb_bits, out_rows);
            }
            DictFilter::HasAllTags { column, tags } => {
                let idx = self
                    .find_tag(column)
                    .ok_or_else(|| format!("unknown tag metadata column {column:?}"))?;
                idx.eval_has_all_into(tags, tomb_bits, out_rows);
            }
            DictFilter::HasAnyTag { column, tags } => {
                let idx = self
                    .find_tag(column)
                    .ok_or_else(|| format!("unknown tag metadata column {column:?}"))?;
                idx.eval_has_any_into(tags, tomb_bits, out_rows, scratch);
            }
        }
        if filters.len() > 1 {
            self.retain_filters(&filters[1..], out_rows, scratch)?;
        }
        Ok(())
    }

    /// Filter an already-sorted, tombstone-free `cand` list in place with all `filters`.
    pub fn retain_filters(
        &self,
        filters: &[DictFilter],
        cand: &mut Vec<u32>,
        scratch: &mut Vec<u32>,
    ) -> std::result::Result<(), String> {
        for f in filters {
            // Always validate column names and UUID format even when `cand` is already empty.
            match f {
                DictFilter::Eq { column, value } => {
                    let (kind, idx) = self
                        .find_dict(column)
                        .ok_or_else(|| format!("unknown dict metadata column {column:?}"))?;
                    let norm = normalize_dict_value(kind, value)?;
                    match idx.code_of(&norm) {
                        Some(code) => idx.eval_eq_retain(code, cand),
                        None => cand.clear(),
                    }
                }
                DictFilter::In { column, values } => {
                    let (kind, idx) = self
                        .find_dict(column)
                        .ok_or_else(|| format!("unknown dict metadata column {column:?}"))?;
                    let mut codes = Vec::with_capacity(values.len());
                    for v in values {
                        let norm = normalize_dict_value(kind, v)?;
                        if let Some(code) = idx.code_of(&norm) {
                            codes.push(code);
                        }
                    }
                    codes.sort_unstable();
                    codes.dedup();
                    idx.eval_in_retain(&codes, cand);
                }
                DictFilter::HasTag { column, tag } => {
                    let idx = self
                        .find_tag(column)
                        .ok_or_else(|| format!("unknown tag metadata column {column:?}"))?;
                    idx.retain_has_tag(tag, cand);
                }
                DictFilter::HasAllTags { column, tags } => {
                    let idx = self
                        .find_tag(column)
                        .ok_or_else(|| format!("unknown tag metadata column {column:?}"))?;
                    idx.retain_has_all(tags, cand);
                }
                DictFilter::HasAnyTag { column, tags } => {
                    let idx = self
                        .find_tag(column)
                        .ok_or_else(|| format!("unknown tag metadata column {column:?}"))?;
                    idx.retain_has_any(tags, cand, scratch);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_canonicalization_and_rejection() {
        let upper = "550E8400-E29B-41D4-A716-446655440000";
        let want = "550e8400-e29b-41d4-a716-446655440000";
        assert_eq!(canonicalize_uuid(upper).unwrap(), want);
        assert_eq!(
            canonicalize_uuid("550E8400e29b41d4A716446655440000").unwrap(),
            want
        );
        assert!(canonicalize_uuid("not-a-uuid").is_err());
        assert!(canonicalize_uuid("550e8400e29b-41d4-a716-446655440000").is_err());
        assert!(canonicalize_uuid("550e8400-e29b-41d4-a716-44665544000g").is_err());
        assert!(canonicalize_uuid("").is_err());
    }

    #[test]
    fn dict_code_index_exact_eq_in_unicode_and_tombstones() {
        let vals = [
            "acme",
            "Đà Nẵng",
            "",
            "acme",
            "Zürich",
            "beta",
            "acme",
            "gamma",
        ];
        let tc = TextColumn::from_strs(&vals);
        let idx = DictCodeIndex::from_text_column(&tc);
        let tomb = [1u64 << 3]; // row 3 tombstoned
        let mut out = Vec::with_capacity(8);
        let cap0 = out.capacity();

        let acme_code = idx.code_of("acme").unwrap();
        idx.eval_eq_into(acme_code, Some(&tomb), &mut out);
        assert_eq!(out, vec![0, 6]);
        assert_eq!(out.capacity(), cap0, "hot eq scan must not reallocate");

        let empty_code = idx.code_of("").unwrap();
        idx.eval_eq_into(empty_code, None, &mut out);
        assert_eq!(out, vec![2]);

        let vn_code = idx.code_of("Đà Nẵng").unwrap();
        let ch_code = idx.code_of("Zürich").unwrap();
        idx.eval_in_into(&[vn_code, ch_code, acme_code], Some(&tomb), &mut out);
        assert_eq!(out, vec![0, 1, 4, 6]);
        assert_eq!(idx.code_of("absent"), None);
    }

    #[test]
    fn tag_posting_index_all_any_and_high_cardinality() {
        let mut rows: Vec<Vec<String>> = Vec::new();
        for r in 0..120usize {
            let mut tags = vec![format!("t{}", r % 80)];
            if r % 2 == 0 {
                tags.push("even".to_string());
            }
            if r % 3 == 0 {
                tags.push("mult3".to_string());
            }
            if r % 5 == 0 {
                tags.push("mult5".to_string());
            }
            rows.push(tags);
        }
        let idx = TagPostingIndex::from_rows(&rows);
        let tomb = [1u64 << 6 | 1u64 << 30]; // tombstone rows 6 and 30
        let mut out = Vec::with_capacity(120);
        let mut scratch = Vec::with_capacity(120);

        idx.eval_has_all_into(
            &["even".into(), "mult3".into(), "mult5".into()],
            Some(&tomb),
            &mut out,
        );
        let want_all: Vec<u32> = (0..120u32)
            .filter(|&r| r % 30 == 0 && r != 6 && r != 30)
            .collect();
        assert_eq!(out, want_all);

        idx.eval_has_any_into(
            &["t79".into(), "t1".into(), "missing".into()],
            None,
            &mut out,
            &mut scratch,
        );
        let want_any: Vec<u32> = (0..120u32)
            .filter(|&r| r % 80 == 79 || r % 80 == 1)
            .collect();
        assert_eq!(out, want_any);

        idx.eval_has_all_into(&[], Some(&tomb), &mut out);
        assert_eq!(out.len(), 118);
        idx.eval_has_any_into(&[], Some(&tomb), &mut out, &mut scratch);
        assert!(out.is_empty());
        idx.eval_has_tag_into("nope", None, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn segment_dict_cache_combines_org_project_agent_and_tags() {
        let orgs = TextColumn::from_strs(&["org-a", "org-a", "org-b", "org-a", "org-a"]);
        let agents = TextColumn::from_strs(&[
            "550e8400-e29b-41d4-a716-446655440001",
            "550e8400-e29b-41d4-a716-446655440002",
            "550e8400-e29b-41d4-a716-446655440001",
            "550e8400-e29b-41d4-a716-446655440001",
            "550e8400-e29b-41d4-a716-446655440001",
        ]);
        let tags = TagPostingIndex::from_rows(&[
            vec!["prod".into(), "finance".into()],
            vec!["prod".into(), "finance".into()],
            vec!["prod".into(), "finance".into()],
            vec!["staging".into()],
            vec!["prod".into(), "finance".into()],
        ]);
        let cache = SegmentDictCache {
            dict_cols: vec![
                (
                    "org_id".into(),
                    DictMetaKind::String,
                    DictCodeIndex::from_text_column(&orgs),
                ),
                (
                    "agent_id".into(),
                    DictMetaKind::Uuid,
                    DictCodeIndex::from_text_column(&agents),
                ),
            ],
            tag_cols: vec![("tags".into(), tags)],
        };
        let filters = [
            DictFilter::eq("org_id", "org-a"),
            DictFilter::eq("agent_id", "550E8400E29B41D4A716446655440001"),
            DictFilter::has_all_tags("tags", ["prod", "finance"]),
        ];
        let tomb = [1u64 << 4];
        let mut out = Vec::with_capacity(8);
        let mut scratch = Vec::with_capacity(8);
        cache
            .eval_filters_into(&filters, Some(&tomb), &mut out, &mut scratch)
            .unwrap();
        assert_eq!(out, vec![0]);

        let bad_uuid = [DictFilter::eq("agent_id", "bad-uuid")];
        assert!(cache
            .eval_filters_into(&bad_uuid, None, &mut out, &mut scratch)
            .is_err());
    }
}
