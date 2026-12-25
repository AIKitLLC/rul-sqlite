//! Store integration for dictionary-encoded `String`/`UUID`/`Tag` metadata
//! and unified `hybrid_search` on [`Collection`] and [`MmapCollection`] (#370).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};

use rulite_columns::{Dictionary, TextColumn, VectorColumn, VectorError};
use rulite_frames::Pred;
use rulite_index::{
    nearest_k, plan_vector_search, HnswSearchScratch, MatchMode, NearestK, PlannerInput,
    QuantCodec, QuantScratch, RowFilter, SearchBackend, SearchPlan,
};
use rulite_store::{ColKind, Column, ColumnDef, MmapColumn, MmapTable, TableData};

use crate::hybrid::{
    exact_vector_distance, fuse_rrf_3way, HybridHit, HybridOutcome, HybridQuery, HybridTextIndex,
};
use crate::meta_dict::{
    decode_dict_meta_kind, encode_dict_meta_kind, f64_to_dict_code, normalize_dict_value,
    normalize_tags, DictCodeIndex, DictFilter, DictMetaKind, DictMetaSpec, SegmentDictCache,
    TagPostingIndex,
};
use crate::{
    collect_id_set, join_id, merge_segment_hits, metric_tag, split_id, valid_collection_name,
    AnnPolicy, Collection, Hit, MetaFilter, Metric, MmapCollection, Neighbor, Result,
    SearchOutcome, VecError, VecStore, COL_ID_HI, COL_ID_LO, COL_VEC,
};

const COL_SCHEMA_NAME: &str = "col_name";
const COL_SCHEMA_KIND: &str = "kind_code";
const COL_TAG_COL: &str = "col_name";
const COL_TAG_VAL: &str = "tag";

pub(crate) fn has_schema_layout(defs: &[ColumnDef]) -> bool {
    defs.len() == 2
        && defs[0].name == COL_SCHEMA_NAME
        && defs[0].kind == ColKind::Text
        && defs[1].name == COL_SCHEMA_KIND
        && defs[1].kind == ColKind::F64
}

pub(crate) fn has_tag_layout(defs: &[ColumnDef]) -> bool {
    defs.len() == 4
        && defs[0].name == COL_TAG_COL
        && defs[0].kind == ColKind::Text
        && defs[1].name == COL_ID_HI
        && defs[1].kind == ColKind::F64
        && defs[2].name == COL_ID_LO
        && defs[2].kind == ColKind::F64
        && defs[3].name == COL_TAG_VAL
        && defs[3].kind == ColKind::Text
}

fn schema_defs() -> Vec<ColumnDef> {
    vec![
        ColumnDef {
            name: COL_SCHEMA_NAME.to_string(),
            kind: ColKind::Text,
        },
        ColumnDef {
            name: COL_SCHEMA_KIND.to_string(),
            kind: ColKind::F64,
        },
    ]
}

fn tag_defs() -> Vec<ColumnDef> {
    vec![
        ColumnDef {
            name: COL_TAG_COL.to_string(),
            kind: ColKind::Text,
        },
        ColumnDef {
            name: COL_ID_HI.to_string(),
            kind: ColKind::F64,
        },
        ColumnDef {
            name: COL_ID_LO.to_string(),
            kind: ColKind::F64,
        },
        ColumnDef {
            name: COL_TAG_VAL.to_string(),
            kind: ColKind::Text,
        },
    ]
}

fn load_schema_kinds_td(
    schema_td: Option<&TableData>,
) -> (HashMap<String, DictMetaKind>, Vec<String>) {
    let mut kinds = HashMap::new();
    let mut tag_names = Vec::new();
    if let Some(td) = schema_td {
        let Column::Text(names) = &td.columns[0] else {
            return (kinds, tag_names);
        };
        let codes = td.columns[1].as_f64();
        for (i, &code) in codes.iter().enumerate().take(td.rows()) {
            if let Some(k) = decode_dict_meta_kind(code) {
                let name = names.value_at(i).to_string();
                if k == DictMetaKind::Tag {
                    tag_names.push(name.clone());
                }
                kinds.insert(name, k);
            }
        }
    }
    (kinds, tag_names)
}

fn load_schema_kinds_mmap(
    schema_mt: Option<&MmapTable>,
) -> (HashMap<String, DictMetaKind>, Vec<String>) {
    let mut kinds = HashMap::new();
    let mut tag_names = Vec::new();
    if let Some(mt) = schema_mt {
        let MmapColumn::Text { dict, codes, .. } = &mt.columns[0] else {
            return (kinds, tag_names);
        };
        let kind_codes = mt.columns[1].as_f64();
        let code_slice = codes.as_slice();
        for i in 0..mt.rows() {
            if let Some(k) = decode_dict_meta_kind(kind_codes[i]) {
                if let Some(code) = f64_to_dict_code(code_slice[i]) {
                    if let Some(name) = dict.value(code) {
                        let s = name.to_string();
                        if k == DictMetaKind::Tag {
                            tag_names.push(s.clone());
                        }
                        kinds.insert(s, k);
                    }
                }
            }
        }
    }
    (kinds, tag_names)
}

pub(crate) fn resolve_schema_from_defs(
    defs: &[ColumnDef],
    schema_td: Option<&TableData>,
) -> (Vec<String>, Vec<(String, DictMetaKind)>, Vec<String>) {
    let (kinds, tag_names) = load_schema_kinds_td(schema_td);
    let mut meta_names = Vec::new();
    let mut dict_specs = Vec::new();
    for d in &defs[3..] {
        match d.kind {
            ColKind::F64 => meta_names.push(d.name.clone()),
            ColKind::Text => {
                let k = kinds.get(&d.name).copied().unwrap_or(DictMetaKind::String);
                dict_specs.push((d.name.clone(), k));
            }
            ColKind::Vector(_) => {}
        }
    }
    (meta_names, dict_specs, tag_names)
}

pub(crate) fn resolve_schema_from_mmap_defs(
    defs: &[ColumnDef],
    schema_mt: Option<&MmapTable>,
) -> (Vec<String>, Vec<(String, DictMetaKind)>, Vec<String>) {
    let (kinds, tag_names) = load_schema_kinds_mmap(schema_mt);
    let mut meta_names = Vec::new();
    let mut dict_specs = Vec::new();
    for d in &defs[3..] {
        match d.kind {
            ColKind::F64 => meta_names.push(d.name.clone()),
            ColKind::Text => {
                let k = kinds.get(&d.name).copied().unwrap_or(DictMetaKind::String);
                dict_specs.push((d.name.clone(), k));
            }
            ColKind::Vector(_) => {}
        }
    }
    (meta_names, dict_specs, tag_names)
}

pub(crate) fn build_schema_table(
    id: u64,
    metric: Metric,
    name: &str,
    dict_specs: &[DictMetaSpec],
) -> TableData {
    let names: Vec<String> = dict_specs.iter().map(|s| s.name.clone()).collect();
    let codes: Vec<f64> = dict_specs
        .iter()
        .map(|s| encode_dict_meta_kind(s.kind))
        .collect();
    TableData {
        id,
        name: format!("vecschema_{}_{}", metric_tag(metric), name),
        defs: schema_defs(),
        fks: Vec::new(),
        columns: vec![
            Column::Text(TextColumn::from_strings(&names)),
            Column::F64(codes),
        ],
        aggs: Vec::new(),
    }
}

pub(crate) fn build_tag_table(
    id: u64,
    metric: Metric,
    name: &str,
    tag_names: &[String],
    live_tags: &HashMap<u64, Vec<Vec<String>>>,
) -> TableData {
    let mut sorted_ids: Vec<u64> = live_tags.keys().copied().collect();
    sorted_ids.sort_unstable();
    let mut col_names = Vec::new();
    let mut id_hi = Vec::new();
    let mut id_lo = Vec::new();
    let mut tags = Vec::new();
    for uid in sorted_ids {
        let Some(row_tag_cols) = live_tags.get(&uid) else {
            continue;
        };
        let (hi, lo) = split_id(uid);
        for (col_ord, col_name) in tag_names.iter().enumerate() {
            if let Some(tlist) = row_tag_cols.get(col_ord) {
                for t in tlist {
                    col_names.push(col_name.clone());
                    id_hi.push(hi);
                    id_lo.push(lo);
                    tags.push(t.clone());
                }
            }
        }
    }
    TableData {
        id,
        name: format!("vectag_{}_{}", metric_tag(metric), name),
        defs: tag_defs(),
        fks: Vec::new(),
        columns: vec![
            Column::Text(TextColumn::from_strings(&col_names)),
            Column::F64(id_hi),
            Column::F64(id_lo),
            Column::Text(TextColumn::from_strings(&tags)),
        ],
        aggs: Vec::new(),
    }
}

pub(crate) fn load_tag_map(
    tag_td: &TableData,
    tag_names: &[String],
) -> HashMap<u64, Vec<Vec<String>>> {
    let mut out: HashMap<u64, Vec<Vec<String>>> = HashMap::new();
    if tag_td.rows() == 0 || tag_names.is_empty() {
        return out;
    }
    let name_to_ord: HashMap<&str, usize> = tag_names
        .iter()
        .enumerate()
        .map(|(i, s)| (s.as_str(), i))
        .collect();
    let (Column::Text(col_names), Column::Text(tag_vals)) =
        (&tag_td.columns[0], &tag_td.columns[3])
    else {
        return out;
    };
    let hi = tag_td.columns[1].as_f64();
    let lo = tag_td.columns[2].as_f64();
    for i in 0..tag_td.rows() {
        let Some(&ord) = name_to_ord.get(col_names.value_at(i)) else {
            continue;
        };
        let id = join_id(hi[i], lo[i]);
        let entry = out
            .entry(id)
            .or_insert_with(|| vec![Vec::new(); tag_names.len()]);
        entry[ord].push(tag_vals.value_at(i).to_string());
    }
    for cols in out.values_mut() {
        for v in cols {
            v.sort();
            v.dedup();
        }
    }
    out
}

fn build_tag_postings_from_td(
    seg_td: &TableData,
    tag_td: Option<&TableData>,
    tag_names: &[String],
) -> Vec<(String, TagPostingIndex)> {
    if tag_names.is_empty() {
        return Vec::new();
    }
    let n = seg_td.rows();
    let hi = seg_td.columns[0].as_f64();
    let lo = seg_td.columns[1].as_f64();
    let mut id_to_row: HashMap<u64, u32> = HashMap::with_capacity(n);
    for r in 0..n {
        id_to_row.insert(join_id(hi[r], lo[r]), r as u32);
    }
    let mut per_col: Vec<Vec<(u32, String)>> = vec![Vec::new(); tag_names.len()];
    if let Some(t_td) = tag_td {
        let name_to_ord: HashMap<&str, usize> = tag_names
            .iter()
            .enumerate()
            .map(|(i, s)| (s.as_str(), i))
            .collect();
        if let (Column::Text(cnames), Column::Text(tvals)) = (&t_td.columns[0], &t_td.columns[3]) {
            let t_hi = t_td.columns[1].as_f64();
            let t_lo = t_td.columns[2].as_f64();
            for i in 0..t_td.rows() {
                let Some(&ord) = name_to_ord.get(cnames.value_at(i)) else {
                    continue;
                };
                if let Some(&seg_row) = id_to_row.get(&join_id(t_hi[i], t_lo[i])) {
                    per_col[ord].push((seg_row, tvals.value_at(i).to_string()));
                }
            }
        }
    }
    tag_names
        .iter()
        .zip(per_col)
        .map(|(name, pairs)| (name.clone(), TagPostingIndex::from_pairs(n, pairs)))
        .collect()
}

fn build_tag_postings_from_mmap(
    seg_mt: &MmapTable,
    tag_mt: Option<&MmapTable>,
    tag_names: &[String],
) -> Vec<(String, TagPostingIndex)> {
    if tag_names.is_empty() {
        return Vec::new();
    }
    let n = seg_mt.rows();
    let hi = seg_mt.columns[0].as_f64();
    let lo = seg_mt.columns[1].as_f64();
    let mut id_to_row: HashMap<u64, u32> = HashMap::with_capacity(n);
    for r in 0..n {
        id_to_row.insert(join_id(hi[r], lo[r]), r as u32);
    }
    let mut per_col: Vec<Vec<(u32, String)>> = vec![Vec::new(); tag_names.len()];
    if let Some(t_mt) = tag_mt {
        let name_to_ord: HashMap<&str, usize> = tag_names
            .iter()
            .enumerate()
            .map(|(i, s)| (s.as_str(), i))
            .collect();
        if let (
            MmapColumn::Text {
                dict: cdict,
                codes: ccodes,
                ..
            },
            MmapColumn::Text {
                dict: tdict,
                codes: tcodes,
                ..
            },
        ) = (&t_mt.columns[0], &t_mt.columns[3])
        {
            let t_hi = t_mt.columns[1].as_f64();
            let t_lo = t_mt.columns[2].as_f64();
            let cc = ccodes.as_slice();
            let tc = tcodes.as_slice();
            for i in 0..t_mt.rows() {
                let Some(cname_code) = f64_to_dict_code(cc[i]) else {
                    continue;
                };
                let Some(cname) = cdict.value(cname_code) else {
                    continue;
                };
                let Some(&ord) = name_to_ord.get(cname) else {
                    continue;
                };
                if let Some(&seg_row) = id_to_row.get(&join_id(t_hi[i], t_lo[i])) {
                    if let Some(tval_code) = f64_to_dict_code(tc[i]) {
                        if let Some(tval) = tdict.value(tval_code) {
                            per_col[ord].push((seg_row, tval.to_string()));
                        }
                    }
                }
            }
        }
    }
    tag_names
        .iter()
        .zip(per_col)
        .map(|(name, pairs)| (name.clone(), TagPostingIndex::from_pairs(n, pairs)))
        .collect()
}

fn build_seg_cache_td(
    td: &TableData,
    num_meta: usize,
    dict_specs: &[(String, DictMetaKind)],
    tag_names: &[String],
    tag_td: Option<&TableData>,
) -> SegmentDictCache {
    let mut dict_cols = Vec::with_capacity(dict_specs.len());
    for (j, (name, kind)) in dict_specs.iter().enumerate() {
        let Column::Text(tc) = &td.columns[3 + num_meta + j] else {
            unreachable!("dict column must be Text");
        };
        dict_cols.push((name.clone(), *kind, DictCodeIndex::from_text_column(tc)));
    }
    let tag_cols = build_tag_postings_from_td(td, tag_td, tag_names);
    SegmentDictCache {
        dict_cols,
        tag_cols,
    }
}

fn build_seg_cache_mmap(
    mt: &MmapTable,
    num_meta: usize,
    dict_specs: &[(String, DictMetaKind)],
    tag_names: &[String],
    tag_mt: Option<&MmapTable>,
) -> SegmentDictCache {
    let mut dict_cols = Vec::with_capacity(dict_specs.len());
    for (j, (name, kind)) in dict_specs.iter().enumerate() {
        let MmapColumn::Text { dict, codes, .. } = &mt.columns[3 + num_meta + j] else {
            unreachable!("mmap dict column must be Text");
        };
        dict_cols.push((
            name.clone(),
            *kind,
            DictCodeIndex::from_parts(dict, codes.as_slice()),
        ));
    }
    let tag_cols = build_tag_postings_from_mmap(mt, tag_mt, tag_names);
    SegmentDictCache {
        dict_cols,
        tag_cols,
    }
}

pub(crate) struct CollectionDictCache {
    base_td: Weak<TableData>,
    delta_td: Option<Weak<TableData>>,
    tag_td: Option<Weak<TableData>>,
    base: SegmentDictCache,
    delta: Option<SegmentDictCache>,
}

impl CollectionDictCache {
    fn is_fresh_for(
        &self,
        base_td: &Arc<TableData>,
        delta_td: Option<&Arc<TableData>>,
        tag_td: Option<&Arc<TableData>>,
    ) -> bool {
        let base_ok = self
            .base_td
            .upgrade()
            .is_some_and(|p| Arc::ptr_eq(&p, base_td));
        let delta_ok = match (&self.delta_td, delta_td) {
            (None, None) => true,
            (Some(w), Some(d)) => w.upgrade().is_some_and(|p| Arc::ptr_eq(&p, d)),
            _ => false,
        };
        let tag_ok = match (&self.tag_td, tag_td) {
            (None, None) => true,
            (Some(w), Some(t)) => w.upgrade().is_some_and(|p| Arc::ptr_eq(&p, t)),
            _ => false,
        };
        base_ok && delta_ok && tag_ok
    }
}

pub(crate) struct MmapDictCache {
    base: SegmentDictCache,
    delta: Option<SegmentDictCache>,
}

impl MmapDictCache {
    fn heap_bytes(&self) -> usize {
        self.base.heap_bytes() + self.delta.as_ref().map_or(0, SegmentDictCache::heap_bytes)
    }
}

fn validate_dict_filter_names(
    dict_specs: &[(String, DictMetaKind)],
    tag_names: &[String],
    dict_filter: &[DictFilter],
) -> Result<()> {
    for f in dict_filter {
        let col = f.column();
        match f {
            DictFilter::Eq { value, .. } => {
                let Some((_, kind)) = dict_specs.iter().find(|(n, _)| n == col) else {
                    return Err(VecError::UnknownMetaColumn(col.to_string()));
                };
                let _ = normalize_dict_value(*kind, value).map_err(VecError::Schema)?;
            }
            DictFilter::In { values, .. } => {
                let Some((_, kind)) = dict_specs.iter().find(|(n, _)| n == col) else {
                    return Err(VecError::UnknownMetaColumn(col.to_string()));
                };
                for v in values {
                    let _ = normalize_dict_value(*kind, v).map_err(VecError::Schema)?;
                }
            }
            DictFilter::HasTag { .. }
            | DictFilter::HasAllTags { .. }
            | DictFilter::HasAnyTag { .. } => {
                if !tag_names.iter().any(|n| n == col) {
                    return Err(VecError::UnknownMetaColumn(col.to_string()));
                }
            }
        }
    }
    Ok(())
}

fn validate_meta_filter_names(meta_names: &[String], meta_filter: &[MetaFilter]) -> Result<()> {
    for p in meta_filter {
        if !meta_names.iter().any(|m| m == &p.column) {
            return Err(VecError::UnknownMetaColumn(p.column.clone()));
        }
    }
    Ok(())
}

fn validate_query_vec(dim: usize, query: &[f32]) -> Result<()> {
    if query.len() != dim {
        return Err(VecError::Vector(VectorError::DimMismatch {
            expected: dim,
            got: query.len(),
        }));
    }
    for (i, &v) in query.iter().enumerate() {
        if !v.is_finite() {
            return Err(VecError::Vector(VectorError::NonFinite { index: i }));
        }
    }
    Ok(())
}

fn dict_of_td(td: &TableData, col_idx: usize) -> &Dictionary {
    let Column::Text(tc) = &td.columns[col_idx] else {
        unreachable!("expected Text column at index {col_idx}");
    };
    &tc.dict
}

fn dict_of_mmap(mt: &MmapTable, col_idx: usize) -> &Dictionary {
    let MmapColumn::Text { dict, .. } = &mt.columns[col_idx] else {
        unreachable!("expected mmap Text column at index {col_idx}");
    };
    dict
}

impl VecStore {
    pub(crate) fn create_collection_with_dict_impl(
        &mut self,
        name: &str,
        dim: usize,
        metric: Metric,
        meta_names: &[&str],
        dict_specs: &[DictMetaSpec],
    ) -> Result<Arc<Collection>> {
        if !valid_collection_name(name) {
            return Err(VecError::Schema(format!(
                "collection name {name:?} must match [A-Za-z0-9_-]+"
            )));
        }
        if self.collections.contains_key(name) {
            return Err(VecError::Schema(format!(
                "collection {name:?} already exists"
            )));
        }
        if dim == 0 {
            return Err(VecError::Vector(VectorError::ZeroDim));
        }
        let mut seen = HashSet::new();
        for m in meta_names {
            if !valid_collection_name(m)
                || [COL_ID_HI, COL_ID_LO, COL_VEC].contains(m)
                || !seen.insert(*m)
            {
                return Err(VecError::Schema(format!(
                    "invalid or duplicate metadata column name {m:?}"
                )));
            }
        }
        let mut single_dict: Vec<(String, DictMetaKind)> = Vec::new();
        let mut tag_names: Vec<String> = Vec::new();
        for spec in dict_specs {
            if !valid_collection_name(&spec.name)
                || [COL_ID_HI, COL_ID_LO, COL_VEC].contains(&spec.name.as_str())
                || !seen.insert(spec.name.as_str())
            {
                return Err(VecError::Schema(format!(
                    "invalid or duplicate dict metadata column name {:?}",
                    spec.name
                )));
            }
            match spec.kind {
                DictMetaKind::String | DictMetaKind::Uuid => {
                    single_dict.push((spec.name.clone(), spec.kind));
                }
                DictMetaKind::Tag => tag_names.push(spec.name.clone()),
            }
        }

        let mut defs = vec![
            ColumnDef {
                name: COL_ID_HI.to_string(),
                kind: ColKind::F64,
            },
            ColumnDef {
                name: COL_ID_LO.to_string(),
                kind: ColKind::F64,
            },
            ColumnDef {
                name: COL_VEC.to_string(),
                kind: ColKind::Vector(dim as u32),
            },
        ];
        for m in meta_names {
            defs.push(ColumnDef {
                name: m.to_string(),
                kind: ColKind::F64,
            });
        }
        for (dn, _) in &single_dict {
            defs.push(ColumnDef {
                name: dn.clone(),
                kind: ColKind::Text,
            });
        }

        let table_id = self
            .next_tid
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let delta_table = self
            .next_tid
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tomb_table = self
            .next_tid
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let schema_table = self
            .next_tid
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let tag_table = self
            .next_tid
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let table_name = format!("vec_{}_{}", metric_tag(metric), name);
        self.store
            .create_table(table_id, &table_name, defs, Vec::new())?;

        if !dict_specs.is_empty() {
            let schema_td = build_schema_table(schema_table, metric, name, dict_specs);
            let mut init_tables = vec![schema_td];
            if !tag_names.is_empty() {
                init_tables.push(build_tag_table(
                    tag_table,
                    metric,
                    name,
                    &tag_names,
                    &HashMap::new(),
                ));
            }
            self.store.commit_tables(init_tables)?;
        }

        let col = Collection::empty(
            self.store.clone(),
            table_id,
            delta_table,
            tomb_table,
            tag_table,
            name.to_string(),
            dim,
            metric,
            meta_names.iter().map(|s| s.to_string()).collect(),
            single_dict,
            tag_names,
        );
        let arc = Arc::new(col);
        self.collections.insert(name.to_string(), arc.clone());
        Ok(arc)
    }
}

impl Collection {
    pub fn dict_meta_specs(&self) -> &[(String, DictMetaKind)] {
        &self.dict_specs
    }

    pub fn tag_meta_names(&self) -> &[String] {
        &self.tag_names
    }

    pub fn has_dict_schema(&self) -> bool {
        !self.dict_specs.is_empty() || !self.tag_names.is_empty()
    }

    /// Attach an in-RAM F9 FTS + Okapi BM25 text index for [`Collection::hybrid_search`].
    pub fn set_text_documents(&self, docs: &[(u64, &str)]) {
        *self.text_index.write().unwrap() = Some(Arc::new(HybridTextIndex::build(docs)));
    }

    pub fn set_text_index(&self, index: Arc<HybridTextIndex>) {
        *self.text_index.write().unwrap() = Some(index);
    }

    pub fn clear_text_index(&self) {
        *self.text_index.write().unwrap() = None;
    }

    fn validate_dict_row(
        &self,
        vector: &[f32],
        meta: &[f64],
        dict_values: &[&str],
        tag_values: &[&[&str]],
    ) -> Result<(Vec<String>, Vec<Vec<String>>)> {
        self.validate_row(vector, meta)?;
        if dict_values.len() != self.dict_specs.len() {
            return Err(VecError::Schema(format!(
                "dict metadata arity {} does not match schema ({} columns)",
                dict_values.len(),
                self.dict_specs.len()
            )));
        }
        if tag_values.len() != self.tag_names.len() {
            return Err(VecError::Schema(format!(
                "tag metadata arity {} does not match schema ({} columns)",
                tag_values.len(),
                self.tag_names.len()
            )));
        }
        let mut norm_dict = Vec::with_capacity(dict_values.len());
        for (&raw, (_, kind)) in dict_values.iter().zip(&self.dict_specs) {
            norm_dict.push(normalize_dict_value(*kind, raw).map_err(VecError::Schema)?);
        }
        let mut norm_tags = Vec::with_capacity(tag_values.len());
        for &raw_list in tag_values {
            let owned: Vec<String> = raw_list.iter().map(|s| (*s).to_string()).collect();
            norm_tags.push(normalize_tags(&owned).map_err(VecError::Schema)?);
        }
        Ok((norm_dict, norm_tags))
    }

    /// Stage a new row with numeric `f64`, single-value `String`/`UUID`, and
    /// multi-value `Tag` metadata. Becomes visible atomically on [`Collection::flush`].
    pub fn insert_with_dict(
        &self,
        id: u64,
        vector: &[f32],
        meta: &[f64],
        dict_values: &[&str],
        tag_values: &[&[&str]],
    ) -> Result<()> {
        let (norm_dict, norm_tags) =
            self.validate_dict_row(vector, meta, dict_values, tag_values)?;
        let mut inner = self.inner.lock().unwrap();
        if inner.is_live(id) {
            return Err(VecError::DuplicateId(id));
        }
        inner.staged_deletes.remove(&id);
        let slot = inner.staged_ids.len();
        inner.staged_ids.push(id);
        inner.staged_alive.push(true);
        inner.staged_flat.extend_from_slice(vector);
        for (j, &v) in meta.iter().enumerate() {
            inner.staged_meta[j].push(v);
        }
        for (j, dv) in norm_dict.into_iter().enumerate() {
            inner.staged_dict[j].push(dv);
        }
        for (j, tv) in norm_tags.into_iter().enumerate() {
            inner.staged_tags[j].push(tv);
        }
        inner.staged_pos.insert(id, slot);
        Ok(())
    }

    /// Stage an insert-or-replace row with numeric, `String`/`UUID`, and `Tag` metadata.
    pub fn upsert_with_dict(
        &self,
        id: u64,
        vector: &[f32],
        meta: &[f64],
        dict_values: &[&str],
        tag_values: &[&[&str]],
    ) -> Result<()> {
        let (norm_dict, norm_tags) =
            self.validate_dict_row(vector, meta, dict_values, tag_values)?;
        let mut inner = self.inner.lock().unwrap();
        inner.staged_deletes.remove(&id);
        if let Some(old_slot) = inner.staged_pos.remove(&id) {
            inner.staged_alive[old_slot] = false;
        }
        let slot = inner.staged_ids.len();
        inner.staged_ids.push(id);
        inner.staged_alive.push(true);
        inner.staged_flat.extend_from_slice(vector);
        for (j, &v) in meta.iter().enumerate() {
            inner.staged_meta[j].push(v);
        }
        for (j, dv) in norm_dict.into_iter().enumerate() {
            inner.staged_dict[j].push(dv);
        }
        for (j, tv) in norm_tags.into_iter().enumerate() {
            inner.staged_tags[j].push(tv);
        }
        inner.staged_pos.insert(id, slot);
        Ok(())
    }

    fn dict_cache_for(
        &self,
        base_td: &Arc<TableData>,
        delta_td: Option<&Arc<TableData>>,
        tag_td: Option<&Arc<TableData>>,
    ) -> Arc<CollectionDictCache> {
        {
            let guard = self.dict_cache.read().unwrap();
            if let Some(c) = guard.as_ref() {
                if c.is_fresh_for(base_td, delta_td, tag_td) {
                    return Arc::clone(c);
                }
            }
        }
        let built = Arc::new(CollectionDictCache {
            base_td: Arc::downgrade(base_td),
            delta_td: delta_td.map(Arc::downgrade),
            tag_td: tag_td.map(Arc::downgrade),
            base: build_seg_cache_td(
                base_td,
                self.meta_names.len(),
                &self.dict_specs,
                &self.tag_names,
                tag_td.map(Arc::as_ref),
            ),
            delta: delta_td.map(|d| {
                build_seg_cache_td(
                    d,
                    self.meta_names.len(),
                    &self.dict_specs,
                    &self.tag_names,
                    tag_td.map(Arc::as_ref),
                )
            }),
        });
        *self.dict_cache.write().unwrap() = Some(Arc::clone(&built));
        built
    }

    /// Evaluate numeric `meta_filter` (via `CAP_NONE` Rul mask program) AND
    /// dictionary/tag `dict_filter` (via Rul mask for single `Eq` when no tags/IN,
    /// else packed `u32` dictionary codes + tag postings) for one segment.
    #[allow(clippy::too_many_arguments)]
    fn eval_combined_filter_td(
        &self,
        td: &TableData,
        seg_cache: &SegmentDictCache,
        meta_filter: Option<&[MetaFilter]>,
        dict_filter: Option<&[DictFilter]>,
        tomb_bits: Option<&[u64]>,
    ) -> Result<Vec<u32>> {
        let n = td.rows();
        let meta_preds = meta_filter.filter(|p| !p.is_empty());
        let dict_preds = dict_filter.filter(|p| !p.is_empty());
        if n == 0 {
            return Ok(Vec::new());
        }
        let mut rows = Vec::new();
        let mut scratch = Vec::new();

        // Single-value `Eq` predicates run through `CAP_NONE` Rul mask when no `In`/`Tag`.
        let only_eq_dict =
            dict_preds.is_some_and(|ds| ds.iter().all(|f| matches!(f, DictFilter::Eq { .. })));
        if only_eq_dict {
            let mut rul_preds: Vec<MetaFilter> = meta_preds.map(|m| m.to_vec()).unwrap_or_default();
            for f in dict_preds.unwrap() {
                if let DictFilter::Eq { column, value } = f {
                    let ord = self
                        .dict_specs
                        .iter()
                        .position(|(nm, _)| nm == column)
                        .ok_or_else(|| VecError::UnknownMetaColumn(column.clone()))?;
                    let kind = self.dict_specs[ord].1;
                    let norm = normalize_dict_value(kind, value).map_err(VecError::Schema)?;
                    let col_idx = 3 + self.meta_names.len() + ord;
                    let Some(code) = dict_of_td(td, col_idx).code(&norm) else {
                        return Ok(Vec::new());
                    };
                    rul_preds.push(MetaFilter {
                        column: column.clone(),
                        pred: Pred::Eq,
                        threshold: code as f64,
                    });
                }
            }
            let mask = self.run_rul_mask_with_dict_td(td, n, &rul_preds)?;
            for (r, &m) in mask.iter().enumerate() {
                if !m {
                    continue;
                }
                if let Some(tb) = tomb_bits {
                    if (tb.get(r >> 6).copied().unwrap_or(0) >> (r & 63)) & 1 != 0 {
                        continue;
                    }
                }
                rows.push(r as u32);
            }
            return Ok(rows);
        }

        if let Some(mp) = meta_preds {
            let mask = self.run_filter_mask(td, n, mp)?;
            for (r, &m) in mask.iter().enumerate() {
                if !m {
                    continue;
                }
                if let Some(tb) = tomb_bits {
                    if (tb.get(r >> 6).copied().unwrap_or(0) >> (r & 63)) & 1 != 0 {
                        continue;
                    }
                }
                rows.push(r as u32);
            }
            if let Some(dp) = dict_preds {
                seg_cache
                    .retain_filters(dp, &mut rows, &mut scratch)
                    .map_err(VecError::Schema)?;
            }
        } else if let Some(dp) = dict_preds {
            seg_cache
                .eval_filters_into(dp, tomb_bits, &mut rows, &mut scratch)
                .map_err(VecError::Schema)?;
        }
        Ok(rows)
    }

    /// Run a `CAP_NONE` Rul mask program accepting both numeric `f64` columns and
    /// `ColKind::Text` dictionary-code columns (exact `u32` integers in `f64`).
    fn run_rul_mask_with_dict_td(
        &self,
        td: &TableData,
        n: usize,
        preds: &[MetaFilter],
    ) -> Result<Vec<bool>> {
        let mut layout_cols: Vec<usize> = Vec::new();
        let mut resolved: Vec<(usize, Pred, f64)> = Vec::with_capacity(preds.len());
        for p in preds {
            let col_idx = if let Some(ord) = self.meta_names.iter().position(|m| m == &p.column) {
                3 + ord
            } else if let Some(ord) = self.dict_specs.iter().position(|(m, _)| m == &p.column) {
                3 + self.meta_names.len() + ord
            } else {
                return Err(VecError::UnknownMetaColumn(p.column.clone()));
            };
            if !layout_cols.contains(&col_idx) {
                layout_cols.push(col_idx);
            }
            resolved.push((col_idx, p.pred, p.threshold));
        }
        let key = format!(
            "{}|{}",
            n,
            resolved
                .iter()
                .map(|(c, p, t)| format!("{c}:{p:?}:{}", t.to_bits()))
                .collect::<Vec<_>>()
                .join(",")
        );
        let prog = {
            let mut inner = self.inner.lock().unwrap();
            match inner.programs.get(&key) {
                Some(p) => Arc::clone(p),
                None => {
                    let built = rulite_rul::build_filter_mask_program(n, &layout_cols, &resolved);
                    let src = rulite_rul::program_to_rul(&built);
                    let assembled = Arc::new(
                        rulite_rul::VerifiedHandle::assemble(&src).map_err(VecError::Rul)?,
                    );
                    inner.programs.insert(key.clone(), Arc::clone(&assembled));
                    assembled
                }
            }
        };
        let inputs: Vec<&[f64]> = layout_cols
            .iter()
            .map(|&ci| td.columns[ci].as_f64())
            .collect();
        let mask = prog.execute_mask(&inputs).map_err(VecError::Rul)?;
        if mask.len() != n {
            return Err(VecError::Rul(format!(
                "mask length {} != row count {n}",
                mask.len()
            )));
        }
        Ok(mask)
    }

    /// Adaptive vector search combining numeric [`MetaFilter`] (Rul `CAP_NONE`)
    /// and dictionary/tag [`DictFilter`] (`String` / `UUID` / `Tag`) pre-filters
    /// under one pinned epoch.
    pub fn search_with_dict_filter(
        &self,
        query: &[f32],
        k: usize,
        policy: AnnPolicy,
        meta_filter: Option<&[MetaFilter]>,
        dict_filter: Option<&[DictFilter]>,
    ) -> Result<SearchOutcome> {
        validate_query_vec(self.dim, query)?;
        if let Some(mf) = meta_filter.filter(|p| !p.is_empty()) {
            validate_meta_filter_names(&self.meta_names, mf)?;
        }
        let has_dict = dict_filter.is_some_and(|p| !p.is_empty());
        if !has_dict {
            return self.search_with_policy(query, k, policy, meta_filter);
        }
        validate_dict_filter_names(&self.dict_specs, &self.tag_names, dict_filter.unwrap())?;

        let reader = self.store.reader();
        let td = reader
            .table(self.table)
            .expect("collection table must exist");
        let delta_td = reader.table(self.delta_table);
        let tomb_td = reader.table(self.tomb_table);
        let tag_td = if self.tag_names.is_empty() {
            None
        } else {
            reader.table(self.tag_table)
        };
        let base_n = td.rows();
        let delta_rows = delta_td.as_ref().map_or(0, |d| d.rows());
        let tomb_rows = tomb_td.as_ref().map_or(0, |t| t.rows());

        let ann = {
            let guard = self.base_ann.read().unwrap();
            guard.as_ref().filter(|a| a.is_fresh_for(&td)).cloned()
        };
        let cache = self.dict_cache_for(&td, delta_td.as_ref(), tag_td.as_ref());

        let tomb_bits_opt = if tomb_rows > 0 && base_n > 0 {
            if let Some(a) = &ann {
                Some(a.tomb_bitset_for(&td, tomb_td.as_ref().unwrap()).0)
            } else {
                let tomb_ids = collect_id_set(
                    tomb_td.as_ref().unwrap().columns[0].as_f64(),
                    tomb_td.as_ref().unwrap().columns[1].as_f64(),
                );
                let hi = td.columns[0].as_f64();
                let lo = td.columns[1].as_f64();
                let mut words = vec![0u64; base_n.div_ceil(64)];
                for i in 0..base_n {
                    if tomb_ids.contains(&join_id(hi[i], lo[i])) {
                        words[i >> 6] |= 1u64 << (i & 63);
                    }
                }
                Some(Arc::new(words))
            }
        } else {
            None
        };

        let base_sel = self.eval_combined_filter_td(
            &td,
            &cache.base,
            meta_filter,
            dict_filter,
            tomb_bits_opt.as_deref().map(Vec::as_slice),
        )?;
        let allowed_rows = base_sel.len();
        let plan = plan_vector_search(&PlannerInput {
            total_rows: base_n,
            allowed_rows,
            dim: self.dim,
            k,
            policy,
            shape: ann.as_ref().map(|a| a.shape),
            has_bq1: ann.as_ref().is_some_and(|a| a.bq1.is_some()),
            has_sq4: ann.as_ref().is_some_and(|a| a.sq4.is_some()),
            has_sq8: ann.as_ref().is_some_and(|a| a.sq8.is_some()),
            has_hnsw: ann.as_ref().is_some_and(|a| a.hnsw.is_some()),
            hnsw_m: ann.as_ref().map_or(16, |a| a.hnsw_m),
        });

        let vec_col = td.columns[2].as_vector().expect("base vec");
        let hi = td.columns[0].as_f64();
        let lo = td.columns[1].as_f64();
        let base_hits = self.run_base_with_sel(
            vec_col,
            hi,
            lo,
            base_n,
            query,
            k,
            &plan,
            ann.as_deref(),
            Some(base_sel),
        )?;

        let delta_hits = if let Some(d_td) = delta_td.as_deref().filter(|d| d.rows() > 0) {
            let d_cache = cache.delta.as_ref().expect("delta cache present");
            let d_sel =
                self.eval_combined_filter_td(d_td, d_cache, meta_filter, dict_filter, None)?;
            let d_vec = d_td.columns[2].as_vector().expect("delta vec");
            let d_hi = d_td.columns[0].as_f64();
            let d_lo = d_td.columns[1].as_f64();
            let nbs = nearest_k(
                d_vec,
                &NearestK {
                    vector_col: 2,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: Some(d_sel),
                },
            )?;
            nbs.into_iter()
                .map(|nb| {
                    let r = nb.row as usize;
                    (
                        base_n + r,
                        Hit {
                            id: join_id(d_hi[r], d_lo[r]),
                            distance: nb.distance,
                        },
                    )
                })
                .collect()
        } else {
            Vec::new()
        };

        Ok(SearchOutcome {
            hits: merge_segment_hits(base_hits, delta_hits, k),
            plan,
            delta_scanned: delta_rows,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn run_base_with_sel(
        &self,
        vec_col: &VectorColumn,
        hi: &[f64],
        lo: &[f64],
        base_n: usize,
        query: &[f32],
        k: usize,
        plan: &SearchPlan,
        ann: Option<&crate::BaseAnn>,
        sel: Option<Vec<u32>>,
    ) -> Result<Vec<(usize, Hit)>> {
        if base_n == 0 || k == 0 || sel.as_ref().is_some_and(Vec::is_empty) {
            return Ok(Vec::new());
        }
        let nbs: Vec<Neighbor> = match (plan.backend, ann) {
            (SearchBackend::QuantizedScan { codec }, Some(a)) => {
                let rerank_k = plan.rerank_k.unwrap_or_else(|| k.saturating_mul(6)).max(k);
                match codec {
                    QuantCodec::Bq1 => a.bq1.as_ref().expect("planned Bq1").search_filtered(
                        vec_col,
                        query,
                        k,
                        self.metric,
                        rerank_k,
                        sel.as_deref(),
                        RowFilter::All,
                    )?,
                    QuantCodec::Sq4 => a.sq4.as_ref().expect("planned Sq4").search_filtered(
                        vec_col,
                        query,
                        k,
                        self.metric,
                        rerank_k,
                        sel.as_deref(),
                        RowFilter::All,
                    )?,
                    QuantCodec::Sq8 => a.sq8.as_ref().expect("planned Sq8").search_filtered(
                        vec_col,
                        query,
                        k,
                        self.metric,
                        rerank_k,
                        sel.as_deref(),
                        RowFilter::All,
                    )?,
                }
            }
            (SearchBackend::Hnsw, Some(a)) => {
                let hnsw = a.hnsw.as_ref().expect("planned Hnsw");
                let ef = plan
                    .ef
                    .unwrap_or_else(|| k.saturating_mul(8).clamp(64, 512));
                let mut scratch = a.take_scratch(base_n);
                let res = if let Some(ref rows) = sel {
                    let mut words = vec![0u64; base_n.div_ceil(64)];
                    for &r in rows {
                        let ri = r as usize;
                        words[ri >> 6] |= 1u64 << (ri & 63);
                    }
                    hnsw.search_filtered_with_scratch(
                        vec_col,
                        query,
                        k,
                        self.metric,
                        ef,
                        RowFilter::IncludeBitset {
                            words: &words,
                            allowed_count: rows.len(),
                        },
                        &mut scratch,
                    )
                } else {
                    hnsw.search_filtered_with_scratch(
                        vec_col,
                        query,
                        k,
                        self.metric,
                        ef,
                        RowFilter::All,
                        &mut scratch,
                    )
                };
                a.return_scratch(scratch);
                res?
            }
            _ => nearest_k(
                vec_col,
                &NearestK {
                    vector_col: 2,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: sel,
                },
            )?,
        };
        Ok(nbs
            .into_iter()
            .map(|nb| {
                let r = nb.row as usize;
                (
                    r,
                    Hit {
                        id: join_id(hi[r], lo[r]),
                        distance: nb.distance,
                    },
                )
            })
            .collect())
    }

    /// Unified 3-way hybrid search (`BM25 + F9 FTS + vector` via [`fuse_rrf_3way`])
    /// combined with numeric [`MetaFilter`] (Rul `CAP_NONE`) and dictionary/tag
    /// [`DictFilter`] (`String` / `UUID` / `Tag`) pre-filters under one pinned epoch.
    pub fn hybrid_search(&self, query: &HybridQuery<'_>, k: usize) -> Result<HybridOutcome> {
        validate_query_vec(self.dim, query.vector)?;
        if let Some(mf) = query.meta_filter.filter(|p| !p.is_empty()) {
            validate_meta_filter_names(&self.meta_names, mf)?;
        }
        if let Some(df) = query.dict_filter.filter(|p| !p.is_empty()) {
            validate_dict_filter_names(&self.dict_specs, &self.tag_names, df)?;
        }

        let reader = self.store.reader();
        let td = reader
            .table(self.table)
            .expect("collection table must exist");
        let delta_td = reader.table(self.delta_table);
        let tomb_td = reader.table(self.tomb_table);
        let tag_td = if self.tag_names.is_empty() {
            None
        } else {
            reader.table(self.tag_table)
        };
        let base_n = td.rows();
        let delta_rows = delta_td.as_ref().map_or(0, |d| d.rows());
        let tomb_rows = tomb_td.as_ref().map_or(0, |t| t.rows());

        let text_idx = self.text_index.read().unwrap().clone();
        let text_q = query.text_query.map(str::trim).filter(|s| !s.is_empty());
        let use_text = text_q.is_some() && text_idx.is_some();
        let vec_k = if use_text {
            query.rrf.candidate_k.max(k)
        } else {
            k
        };

        let ann = {
            let guard = self.base_ann.read().unwrap();
            guard.as_ref().filter(|a| a.is_fresh_for(&td)).cloned()
        };
        let has_meta = query.meta_filter.is_some_and(|p| !p.is_empty());
        let has_dict = query.dict_filter.is_some_and(|p| !p.is_empty());
        let tomb_bits_opt = if tomb_rows > 0 && base_n > 0 {
            let tomb_ids = collect_id_set(
                tomb_td.as_ref().unwrap().columns[0].as_f64(),
                tomb_td.as_ref().unwrap().columns[1].as_f64(),
            );
            let hi = td.columns[0].as_f64();
            let lo = td.columns[1].as_f64();
            let mut words = vec![0u64; base_n.div_ceil(64)];
            for i in 0..base_n {
                if tomb_ids.contains(&join_id(hi[i], lo[i])) {
                    words[i >> 6] |= 1u64 << (i & 63);
                }
            }
            Some(words)
        } else {
            None
        };

        let base_vec = td.columns[2].as_vector().expect("base vec");
        let b_hi = td.columns[0].as_f64();
        let b_lo = td.columns[1].as_f64();

        let (base_sel_opt, delta_sel_opt): (Option<Vec<u32>>, Option<Vec<u32>>) =
            if has_meta || has_dict {
                let cache = if has_dict {
                    Some(self.dict_cache_for(&td, delta_td.as_ref(), tag_td.as_ref()))
                } else {
                    None
                };
                let empty_cache = SegmentDictCache::default();
                let b_cache = cache.as_ref().map_or(&empty_cache, |c| &c.base);
                let b_sel = self.eval_combined_filter_td(
                    &td,
                    b_cache,
                    query.meta_filter,
                    query.dict_filter,
                    tomb_bits_opt.as_deref(),
                )?;
                let d_sel = if let Some(d_td) = delta_td.as_deref().filter(|d| d.rows() > 0) {
                    let d_cache = cache
                        .as_ref()
                        .and_then(|c| c.delta.as_ref())
                        .unwrap_or(&empty_cache);
                    Some(self.eval_combined_filter_td(
                        d_td,
                        d_cache,
                        query.meta_filter,
                        query.dict_filter,
                        None,
                    )?)
                } else {
                    None
                };
                (Some(b_sel), d_sel)
            } else if let Some(tb) = &tomb_bits_opt {
                let mut live = Vec::with_capacity(base_n.saturating_sub(tomb_rows));
                for r in 0..base_n {
                    if (tb[r >> 6] >> (r & 63)) & 1 == 0 {
                        live.push(r as u32);
                    }
                }
                (Some(live), None)
            } else {
                (None, None)
            };

        let base_allowed = base_sel_opt.as_ref().map_or(base_n, Vec::len);
        let delta_allowed = match (&delta_td, &delta_sel_opt) {
            (Some(d), Some(sel)) if d.rows() > 0 => sel.len(),
            (Some(d), None) => d.rows(),
            _ => 0,
        };
        let filtered_rows = base_allowed + delta_allowed;

        let plan = plan_vector_search(&PlannerInput {
            total_rows: base_n,
            allowed_rows: base_allowed,
            dim: self.dim,
            k: vec_k,
            policy: query.policy,
            shape: ann.as_ref().map(|a| a.shape),
            has_bq1: ann.as_ref().is_some_and(|a| a.bq1.is_some()),
            has_sq4: ann.as_ref().is_some_and(|a| a.sq4.is_some()),
            has_sq8: ann.as_ref().is_some_and(|a| a.sq8.is_some()),
            has_hnsw: ann.as_ref().is_some_and(|a| a.hnsw.is_some()),
            hnsw_m: ann.as_ref().map_or(16, |a| a.hnsw_m),
        });

        if k == 0 || filtered_rows == 0 {
            return Ok(HybridOutcome {
                hits: Vec::new(),
                plan,
                delta_scanned: delta_rows,
                filtered_rows,
            });
        }

        // Build the single `id -> logical_pos` map BEFORE moving `base_sel_opt` /
        // `delta_sel_opt` into vector search (avoids cloning `sel` AND eliminates
        // the redundant `live_ids` HashSet and `logical_to_id` HashMap).
        let id_to_logical_opt: Option<HashMap<u64, u32>> = if use_text {
            let mut id_to_logical: HashMap<u64, u32> = HashMap::with_capacity(filtered_rows);
            match &base_sel_opt {
                Some(sel) => {
                    for &r in sel {
                        id_to_logical.insert(join_id(b_hi[r as usize], b_lo[r as usize]), r);
                    }
                }
                None => {
                    for r in 0..base_n {
                        id_to_logical.insert(join_id(b_hi[r], b_lo[r]), r as u32);
                    }
                }
            }
            if let Some(d_td) = delta_td.as_deref().filter(|d| d.rows() > 0) {
                let d_hi = d_td.columns[0].as_f64();
                let d_lo = d_td.columns[1].as_f64();
                match &delta_sel_opt {
                    Some(sel) => {
                        for &r in sel {
                            let lpos = (base_n + r as usize) as u32;
                            id_to_logical.insert(join_id(d_hi[r as usize], d_lo[r as usize]), lpos);
                        }
                    }
                    None => {
                        for r in 0..d_td.rows() {
                            let lpos = (base_n + r) as u32;
                            id_to_logical.insert(join_id(d_hi[r], d_lo[r]), lpos);
                        }
                    }
                }
            }
            Some(id_to_logical)
        } else {
            None
        };

        let base_hits = self.run_base_with_sel(
            base_vec,
            b_hi,
            b_lo,
            base_n,
            query.vector,
            vec_k,
            &plan,
            ann.as_deref(),
            base_sel_opt,
        )?;

        let delta_hits = if let Some(d_td) = delta_td.as_deref().filter(|d| d.rows() > 0) {
            let d_vec = d_td.columns[2].as_vector().expect("delta vec");
            let d_hi = d_td.columns[0].as_f64();
            let d_lo = d_td.columns[1].as_f64();
            let nbs = nearest_k(
                d_vec,
                &NearestK {
                    vector_col: 2,
                    query: query.vector.to_vec(),
                    k: vec_k,
                    metric: self.metric,
                    filter: delta_sel_opt,
                },
            )?;
            nbs.into_iter()
                .map(|nb| {
                    let r = nb.row as usize;
                    (
                        base_n + r,
                        Hit {
                            id: join_id(d_hi[r], d_lo[r]),
                            distance: nb.distance,
                        },
                    )
                })
                .collect()
        } else {
            Vec::new()
        };

        let vec_merged = merge_segment_hits(base_hits, delta_hits, vec_k);
        if !use_text {
            let hits = vec_merged
                .into_iter()
                .enumerate()
                .map(|(i, h)| HybridHit {
                    id: h.id,
                    rrf_score: 0.0,
                    vector_distance: h.distance,
                    bm25_score: 0.0,
                    fts_matched: false,
                    vector_rank: Some(i + 1),
                    bm25_rank: None,
                    fts_rank: None,
                })
                .collect();
            return Ok(HybridOutcome {
                hits,
                plan,
                delta_scanned: delta_rows,
                filtered_rows,
            });
        }

        let id_to_logical = id_to_logical_opt.expect("built when use_text");
        let t_idx = text_idx.unwrap();
        let tq = text_q.unwrap();
        let bm25_ext = t_idx.score_bm25_with(tq, |id| id_to_logical.contains_key(&id));
        let mut bm25_logical: Vec<(u32, f64)> = bm25_ext
            .into_iter()
            .filter_map(|(id, s)| id_to_logical.get(&id).map(|&lp| (lp, s)))
            .collect();
        bm25_logical.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));

        let fts_all_logical: Vec<u32> = t_idx
            .fts_match_with(tq, MatchMode::All, |id| id_to_logical.contains_key(&id))
            .into_iter()
            .filter_map(|id| id_to_logical.get(&id).copied())
            .collect();
        let fts_any_set: HashSet<u32> = t_idx
            .fts_match_with(tq, MatchMode::Any, |id| id_to_logical.contains_key(&id))
            .into_iter()
            .filter_map(|id| id_to_logical.get(&id).copied())
            .collect();
        let vec_logical: Vec<(u32, f64)> = vec_merged
            .into_iter()
            .filter_map(|h| id_to_logical.get(&h.id).map(|&lp| (lp, h.distance)))
            .collect();

        let d_hi_opt = delta_td.as_deref().map(|d| d.columns[0].as_f64());
        let d_lo_opt = delta_td.as_deref().map(|d| d.columns[1].as_f64());
        let d_vec_opt = delta_td.as_deref().and_then(|d| d.columns[2].as_vector());
        let fused = fuse_rrf_3way(
            &bm25_logical,
            &fts_all_logical,
            &vec_logical,
            query.rrf,
            k,
            |lpos| {
                let lp = lpos as usize;
                if lp < base_n {
                    exact_vector_distance(self.metric, base_vec.row(lp), query.vector)
                } else {
                    exact_vector_distance(
                        self.metric,
                        d_vec_opt.expect("delta vec").row(lp - base_n),
                        query.vector,
                    )
                }
            },
        );
        let hits = fused
            .into_iter()
            .map(|rh| {
                let lp = rh.row as usize;
                let id = if lp < base_n {
                    join_id(b_hi[lp], b_lo[lp])
                } else {
                    let dr = lp - base_n;
                    join_id(
                        d_hi_opt.expect("delta hi")[dr],
                        d_lo_opt.expect("delta lo")[dr],
                    )
                };
                HybridHit {
                    id,
                    rrf_score: rh.rrf_score,
                    vector_distance: rh.vector_distance,
                    bm25_score: rh.bm25_score,
                    fts_matched: fts_any_set.contains(&rh.row),
                    vector_rank: rh.vector_rank,
                    bm25_rank: rh.bm25_rank,
                    fts_rank: rh.fts_rank,
                }
            })
            .collect();
        Ok(HybridOutcome {
            hits,
            plan,
            delta_scanned: delta_rows,
            filtered_rows,
        })
    }
}

impl MmapCollection {
    pub fn dict_meta_specs(&self) -> &[(String, DictMetaKind)] {
        &self.dict_specs
    }

    pub fn tag_meta_names(&self) -> &[String] {
        &self.tag_names
    }

    pub fn has_dict_schema(&self) -> bool {
        !self.dict_specs.is_empty() || !self.tag_names.is_empty()
    }

    pub fn set_text_documents(&self, docs: &[(u64, &str)]) {
        *self.text_index.write().unwrap() = Some(Arc::new(HybridTextIndex::build(docs)));
    }

    pub fn set_text_index(&self, index: Arc<HybridTextIndex>) {
        *self.text_index.write().unwrap() = Some(index);
    }

    pub fn clear_text_index(&self) {
        *self.text_index.write().unwrap() = None;
    }

    /// Eagerly build and cache packed `u32` dictionary codes + tag posting lists
    /// for zero-allocation hot-path pre-filtering. Returns approximate heap bytes.
    pub fn load_dict_cache(&self) -> Result<usize> {
        let cache = self.get_or_build_dict_cache();
        Ok(cache.heap_bytes())
    }

    fn get_or_build_dict_cache(&self) -> Arc<MmapDictCache> {
        if let Some(c) = self.dict_cache.read().unwrap().as_ref() {
            return Arc::clone(c);
        }
        let mt = self.snapshot.table(self.table).expect("base table");
        let delta_mt = self.delta_table.and_then(|id| self.snapshot.table(id));
        let tag_mt = self.tag_table.and_then(|id| self.snapshot.table(id));
        let built = Arc::new(MmapDictCache {
            base: build_seg_cache_mmap(
                mt,
                self.meta_names.len(),
                &self.dict_specs,
                &self.tag_names,
                tag_mt,
            ),
            delta: delta_mt.map(|d| {
                build_seg_cache_mmap(
                    d,
                    self.meta_names.len(),
                    &self.dict_specs,
                    &self.tag_names,
                    tag_mt,
                )
            }),
        });
        *self.dict_cache.write().unwrap() = Some(Arc::clone(&built));
        built
    }

    fn run_rul_mask_with_dict_mmap(
        &self,
        mt: &MmapTable,
        n: usize,
        preds: &[MetaFilter],
    ) -> Result<Vec<bool>> {
        let mut layout_cols: Vec<usize> = Vec::new();
        let mut resolved: Vec<(usize, Pred, f64)> = Vec::with_capacity(preds.len());
        for p in preds {
            let col_idx = if let Some(ord) = self.meta_names.iter().position(|m| m == &p.column) {
                3 + ord
            } else if let Some(ord) = self.dict_specs.iter().position(|(m, _)| m == &p.column) {
                3 + self.meta_names.len() + ord
            } else {
                return Err(VecError::UnknownMetaColumn(p.column.clone()));
            };
            if !layout_cols.contains(&col_idx) {
                layout_cols.push(col_idx);
            }
            resolved.push((col_idx, p.pred, p.threshold));
        }
        let key = format!(
            "{}|{}",
            n,
            resolved
                .iter()
                .map(|(c, p, t)| format!("{c}:{p:?}:{}", t.to_bits()))
                .collect::<Vec<_>>()
                .join(",")
        );
        let prog = {
            let mut progs = self.programs.lock().unwrap();
            match progs.get(&key) {
                Some(p) => Arc::clone(p),
                None => {
                    let built = rulite_rul::build_filter_mask_program(n, &layout_cols, &resolved);
                    let src = rulite_rul::program_to_rul(&built);
                    let assembled = Arc::new(
                        rulite_rul::VerifiedHandle::assemble(&src).map_err(VecError::Rul)?,
                    );
                    progs.insert(key.clone(), Arc::clone(&assembled));
                    assembled
                }
            }
        };
        let inputs: Vec<&[f64]> = layout_cols
            .iter()
            .map(|&ci| mt.columns[ci].as_f64())
            .collect();
        let mask = prog.execute_mask(&inputs).map_err(VecError::Rul)?;
        if mask.len() != n {
            return Err(VecError::Rul(format!(
                "mask length {} != row count {n}",
                mask.len()
            )));
        }
        Ok(mask)
    }

    fn eval_combined_filter_mmap(
        &self,
        mt: &MmapTable,
        seg_cache: &SegmentDictCache,
        meta_filter: Option<&[MetaFilter]>,
        dict_filter: Option<&[DictFilter]>,
        tomb_bits: Option<&[u64]>,
    ) -> Result<Vec<u32>> {
        let n = mt.rows();
        let meta_preds = meta_filter.filter(|p| !p.is_empty());
        let dict_preds = dict_filter.filter(|p| !p.is_empty());
        if n == 0 {
            return Ok(Vec::new());
        }
        let mut rows = Vec::new();
        let mut scratch = Vec::new();

        let only_eq_dict =
            dict_preds.is_some_and(|ds| ds.iter().all(|f| matches!(f, DictFilter::Eq { .. })));
        if only_eq_dict {
            let mut rul_preds: Vec<MetaFilter> = meta_preds.map(|m| m.to_vec()).unwrap_or_default();
            for f in dict_preds.unwrap() {
                if let DictFilter::Eq { column, value } = f {
                    let ord = self
                        .dict_specs
                        .iter()
                        .position(|(nm, _)| nm == column)
                        .ok_or_else(|| VecError::UnknownMetaColumn(column.clone()))?;
                    let kind = self.dict_specs[ord].1;
                    let norm = normalize_dict_value(kind, value).map_err(VecError::Schema)?;
                    let col_idx = 3 + self.meta_names.len() + ord;
                    let Some(code) = dict_of_mmap(mt, col_idx).code(&norm) else {
                        return Ok(Vec::new());
                    };
                    rul_preds.push(MetaFilter {
                        column: column.clone(),
                        pred: Pred::Eq,
                        threshold: code as f64,
                    });
                }
            }
            let mask = self.run_rul_mask_with_dict_mmap(mt, n, &rul_preds)?;
            for (r, &m) in mask.iter().enumerate() {
                if !m {
                    continue;
                }
                if let Some(tb) = tomb_bits {
                    if (tb.get(r >> 6).copied().unwrap_or(0) >> (r & 63)) & 1 != 0 {
                        continue;
                    }
                }
                rows.push(r as u32);
            }
            return Ok(rows);
        }

        if let Some(mp) = meta_preds {
            let mask = self.run_filter_mask(mt, n, mp)?;
            for (r, &m) in mask.iter().enumerate() {
                if !m {
                    continue;
                }
                if let Some(tb) = tomb_bits {
                    if (tb.get(r >> 6).copied().unwrap_or(0) >> (r & 63)) & 1 != 0 {
                        continue;
                    }
                }
                rows.push(r as u32);
            }
            if let Some(dp) = dict_preds {
                seg_cache
                    .retain_filters(dp, &mut rows, &mut scratch)
                    .map_err(VecError::Schema)?;
            }
        } else if let Some(dp) = dict_preds {
            seg_cache
                .eval_filters_into(dp, tomb_bits, &mut rows, &mut scratch)
                .map_err(VecError::Schema)?;
        }
        Ok(rows)
    }

    #[allow(clippy::too_many_arguments)]
    fn run_mmap_base_with_sel(
        &self,
        vec_col: &rulite_store::MmapVecColumn,
        hi: &[f64],
        lo: &[f64],
        base_n: usize,
        query: &[f32],
        k: usize,
        plan: &SearchPlan,
        ann: Option<&crate::MmapBaseAnn>,
        sel: Option<Vec<u32>>,
    ) -> Result<Vec<(usize, Hit)>> {
        if base_n == 0 || k == 0 || sel.as_ref().is_some_and(Vec::is_empty) {
            return Ok(Vec::new());
        }
        let nbs: Vec<Neighbor> = match (plan.backend, ann) {
            (SearchBackend::QuantizedScan { codec }, Some(a)) => {
                let rerank_k = plan.rerank_k.unwrap_or_else(|| k.saturating_mul(6)).max(k);
                if let Some(raw_bytes) = vec_col.raw_le_bytes() {
                    match codec {
                        QuantCodec::Bq1 => a
                            .bq1
                            .as_ref()
                            .expect("planned Bq1")
                            .search_filtered_le_bytes(
                                base_n,
                                self.dim,
                                raw_bytes,
                                query,
                                k,
                                self.metric,
                                rerank_k,
                                sel.as_deref(),
                                RowFilter::All,
                            )?,
                        QuantCodec::Sq4 => a
                            .sq4
                            .as_ref()
                            .expect("planned Sq4")
                            .search_filtered_le_bytes(
                                base_n,
                                self.dim,
                                raw_bytes,
                                query,
                                k,
                                self.metric,
                                rerank_k,
                                sel.as_deref(),
                                RowFilter::All,
                            )?,
                        QuantCodec::Sq8 => a
                            .sq8
                            .as_ref()
                            .expect("planned Sq8")
                            .search_filtered_le_bytes(
                                base_n,
                                self.dim,
                                raw_bytes,
                                query,
                                k,
                                self.metric,
                                rerank_k,
                                sel.as_deref(),
                                RowFilter::All,
                            )?,
                    }
                } else {
                    let owned_ref;
                    let owned = if let Some(o) = vec_col.as_owned() {
                        o
                    } else {
                        owned_ref = vec_col.to_vector_column()?;
                        &owned_ref
                    };
                    match codec {
                        QuantCodec::Bq1 => a.bq1.as_ref().expect("planned Bq1").search_filtered(
                            owned,
                            query,
                            k,
                            self.metric,
                            rerank_k,
                            sel.as_deref(),
                            RowFilter::All,
                        )?,
                        QuantCodec::Sq4 => a.sq4.as_ref().expect("planned Sq4").search_filtered(
                            owned,
                            query,
                            k,
                            self.metric,
                            rerank_k,
                            sel.as_deref(),
                            RowFilter::All,
                        )?,
                        QuantCodec::Sq8 => a.sq8.as_ref().expect("planned Sq8").search_filtered(
                            owned,
                            query,
                            k,
                            self.metric,
                            rerank_k,
                            sel.as_deref(),
                            RowFilter::All,
                        )?,
                    }
                }
            }
            (SearchBackend::Hnsw, Some(a)) => {
                let hnsw = a.hnsw.as_ref().expect("planned Hnsw");
                let ef = plan.ef.unwrap_or_else(|| k.saturating_mul(6).max(64));
                let mut scratch = HnswSearchScratch::new(base_n);
                let include_words = sel.as_ref().map(|rows| {
                    let mut words = vec![0u64; base_n.div_ceil(64)];
                    for &r in rows {
                        words[(r as usize) >> 6] |= 1u64 << (r & 63);
                    }
                    words
                });
                let rf = match (&include_words, &sel) {
                    (Some(words), Some(rows)) => RowFilter::IncludeBitset {
                        words,
                        allowed_count: rows.len(),
                    },
                    _ => RowFilter::All,
                };
                if let Some(raw_bytes) = vec_col.raw_le_bytes() {
                    hnsw.search_filtered_le_bytes_with_scratch(
                        base_n,
                        self.dim,
                        raw_bytes,
                        query,
                        k,
                        self.metric,
                        ef,
                        rf,
                        &mut scratch,
                    )?
                } else {
                    let owned_ref;
                    let owned = if let Some(o) = vec_col.as_owned() {
                        o
                    } else {
                        owned_ref = vec_col.to_vector_column()?;
                        &owned_ref
                    };
                    hnsw.search_filtered_with_scratch(
                        owned,
                        query,
                        k,
                        self.metric,
                        ef,
                        rf,
                        &mut scratch,
                    )?
                }
            }
            _ => {
                let req = NearestK {
                    vector_col: 2,
                    query: query.to_vec(),
                    k,
                    metric: self.metric,
                    filter: sel,
                };
                self.run_mmap_nearest(vec_col, base_n, &req)?
            }
        };
        Ok(nbs
            .into_iter()
            .map(|nb| {
                let r = nb.row as usize;
                (
                    r,
                    Hit {
                        id: join_id(hi[r], lo[r]),
                        distance: nb.distance,
                    },
                )
            })
            .collect())
    }

    /// Adaptive vector search combining numeric [`MetaFilter`] and dictionary/tag
    /// [`DictFilter`] pre-filters over a read-only mmap snapshot.
    pub fn search_with_dict_filter(
        &self,
        query: &[f32],
        k: usize,
        policy: AnnPolicy,
        meta_filter: Option<&[MetaFilter]>,
        dict_filter: Option<&[DictFilter]>,
    ) -> Result<SearchOutcome> {
        validate_query_vec(self.dim, query)?;
        if let Some(mf) = meta_filter.filter(|p| !p.is_empty()) {
            validate_meta_filter_names(&self.meta_names, mf)?;
        }
        if !dict_filter.is_some_and(|p| !p.is_empty()) {
            return self.search_with_policy(query, k, policy, meta_filter);
        }
        validate_dict_filter_names(&self.dict_specs, &self.tag_names, dict_filter.unwrap())?;

        let mt = self.snapshot.table(self.table).expect("base table");
        let delta_mt = self.delta_table.and_then(|id| self.snapshot.table(id));
        let tomb_mt = self.tomb_table.and_then(|id| self.snapshot.table(id));
        let base_n = mt.rows();
        let delta_rows = delta_mt.map_or(0, |d| d.rows());
        let tomb_rows = tomb_mt.map_or(0, |t| t.rows());

        let ann = self.mmap_ann.read().unwrap().clone();
        let cache = self.get_or_build_dict_cache();

        let tomb_bits_opt = if let Some((tb, _)) = ann.as_ref().and_then(|a| a.tomb_bits.as_ref()) {
            Some(tb.clone())
        } else if tomb_rows > 0 && base_n > 0 {
            let tomb_ids = collect_id_set(
                tomb_mt.unwrap().columns[0].as_f64(),
                tomb_mt.unwrap().columns[1].as_f64(),
            );
            let hi = mt.columns[0].as_f64();
            let lo = mt.columns[1].as_f64();
            let mut words = vec![0u64; base_n.div_ceil(64)];
            for i in 0..base_n {
                if tomb_ids.contains(&join_id(hi[i], lo[i])) {
                    words[i >> 6] |= 1u64 << (i & 63);
                }
            }
            Some(Arc::new(words))
        } else {
            None
        };

        let base_sel = self.eval_combined_filter_mmap(
            mt,
            &cache.base,
            meta_filter,
            dict_filter,
            tomb_bits_opt.as_deref().map(Vec::as_slice),
        )?;
        let allowed_rows = base_sel.len();
        let plan = plan_vector_search(&PlannerInput {
            total_rows: base_n,
            allowed_rows,
            dim: self.dim,
            k,
            policy,
            shape: ann.as_ref().map(|a| a.shape),
            has_bq1: ann.as_ref().is_some_and(|a| a.bq1.is_some()),
            has_sq4: ann.as_ref().is_some_and(|a| a.sq4.is_some()),
            has_sq8: ann.as_ref().is_some_and(|a| a.sq8.is_some()),
            has_hnsw: ann.as_ref().is_some_and(|a| a.hnsw.is_some()),
            hnsw_m: ann
                .as_ref()
                .and_then(|a| a.hnsw.as_ref())
                .map_or(16, |h| h.m()),
        });

        let vec_col = mt.columns[2].as_vector().expect("base vec");
        let hi = mt.columns[0].as_f64();
        let lo = mt.columns[1].as_f64();
        let base_hits = self.run_mmap_base_with_sel(
            vec_col,
            hi,
            lo,
            base_n,
            query,
            k,
            &plan,
            ann.as_deref(),
            Some(base_sel),
        )?;

        let delta_hits = if let Some(d_mt) = delta_mt.filter(|d| d.rows() > 0) {
            let d_cache = cache.delta.as_ref().expect("delta cache present");
            let d_sel =
                self.eval_combined_filter_mmap(d_mt, d_cache, meta_filter, dict_filter, None)?;
            let d_vec = d_mt.columns[2].as_vector().expect("delta vec");
            let d_hi = d_mt.columns[0].as_f64();
            let d_lo = d_mt.columns[1].as_f64();
            let req = NearestK {
                vector_col: 2,
                query: query.to_vec(),
                k,
                metric: self.metric,
                filter: Some(d_sel),
            };
            self.run_mmap_nearest(d_vec, d_mt.rows(), &req)?
                .into_iter()
                .map(|nb| {
                    let r = nb.row as usize;
                    (
                        base_n + r,
                        Hit {
                            id: join_id(d_hi[r], d_lo[r]),
                            distance: nb.distance,
                        },
                    )
                })
                .collect()
        } else {
            Vec::new()
        };

        Ok(SearchOutcome {
            hits: merge_segment_hits(base_hits, delta_hits, k),
            plan,
            delta_scanned: delta_rows,
        })
    }

    /// Zero-allocation deterministic single-thread hot-path search combining
    /// numeric [`MetaFilter`] and packed `u32` dictionary/tag [`DictFilter`]
    /// pre-filters (`0 B` steady-state heap allocation when buffers are pre-sized
    /// and [`MmapCollection::load_dict_cache`] has been called).
    #[allow(clippy::too_many_arguments)]
    pub fn search_hot_dict_filtered_with_scratch(
        &self,
        query: &[f32],
        k: usize,
        codec: QuantCodec,
        rerank_k: usize,
        meta_filter: Option<&[MetaFilter]>,
        dict_filter: Option<&[DictFilter]>,
        rows_buf: &mut Vec<u32>,
        dict_scratch: &mut Vec<u32>,
        scratch: &mut QuantScratch,
        out_nbs: &mut Vec<Neighbor>,
        out_hits: &mut Vec<Hit>,
    ) -> Result<()> {
        rows_buf.clear();
        dict_scratch.clear();
        out_nbs.clear();
        out_hits.clear();
        validate_query_vec(self.dim, query)?;
        let meta_preds = meta_filter.filter(|p| !p.is_empty());
        let dict_preds = dict_filter.filter(|p| !p.is_empty());
        if dict_preds.is_none() {
            return self.search_hot_filtered_with_scratch(
                query, k, codec, rerank_k, meta_preds, rows_buf, scratch, out_nbs, out_hits,
            );
        }
        if let Some(mp) = meta_preds {
            validate_meta_filter_names(&self.meta_names, mp)?;
        }
        validate_dict_filter_names(&self.dict_specs, &self.tag_names, dict_preds.unwrap())?;

        let mt = self.snapshot.table(self.table).expect("base table");
        let base_n = mt.rows();
        let ann = self.mmap_ann.read().unwrap().clone();
        let tomb_words = ann
            .as_ref()
            .and_then(|a| a.tomb_bits.as_ref())
            .map(|(tb, _)| tb.as_slice());
        let cache = self.get_or_build_dict_cache();

        if let Some(mp) = meta_preds {
            self.run_filter_into(mt, base_n, mp, tomb_words, rows_buf)?;
            cache
                .base
                .retain_filters(dict_preds.unwrap(), rows_buf, dict_scratch)
                .map_err(VecError::Schema)?;
        } else {
            cache
                .base
                .eval_filters_into(dict_preds.unwrap(), tomb_words, rows_buf, dict_scratch)
                .map_err(VecError::Schema)?;
        }

        self.search_hot_rows_with_scratch(
            query, k, codec, rerank_k, rows_buf, scratch, out_nbs, out_hits,
        )
    }

    /// Unified 3-way hybrid search (`BM25 + F9 FTS + vector` via [`fuse_rrf_3way`])
    /// over a read-only mmap snapshot with numeric + dictionary/tag pre-filters.
    pub fn hybrid_search(&self, query: &HybridQuery<'_>, k: usize) -> Result<HybridOutcome> {
        validate_query_vec(self.dim, query.vector)?;
        if let Some(mf) = query.meta_filter.filter(|p| !p.is_empty()) {
            validate_meta_filter_names(&self.meta_names, mf)?;
        }
        if let Some(df) = query.dict_filter.filter(|p| !p.is_empty()) {
            validate_dict_filter_names(&self.dict_specs, &self.tag_names, df)?;
        }

        let mt = self.snapshot.table(self.table).expect("base table");
        let delta_mt = self.delta_table.and_then(|id| self.snapshot.table(id));
        let tomb_mt = self.tomb_table.and_then(|id| self.snapshot.table(id));
        let base_n = mt.rows();
        let delta_rows = delta_mt.map_or(0, |d| d.rows());
        let tomb_rows = tomb_mt.map_or(0, |t| t.rows());

        let text_idx = self.text_index.read().unwrap().clone();
        let text_q = query.text_query.map(str::trim).filter(|s| !s.is_empty());
        let use_text = text_q.is_some() && text_idx.is_some();
        let vec_k = if use_text {
            query.rrf.candidate_k.max(k)
        } else {
            k
        };

        let ann = self.mmap_ann.read().unwrap().clone();
        let has_meta = query.meta_filter.is_some_and(|p| !p.is_empty());
        let has_dict = query.dict_filter.is_some_and(|p| !p.is_empty());
        let tomb_bits_opt = if let Some((tb, _)) = ann.as_ref().and_then(|a| a.tomb_bits.as_ref()) {
            Some(tb.clone())
        } else if tomb_rows > 0 && base_n > 0 {
            let tomb_ids = collect_id_set(
                tomb_mt.unwrap().columns[0].as_f64(),
                tomb_mt.unwrap().columns[1].as_f64(),
            );
            let hi = mt.columns[0].as_f64();
            let lo = mt.columns[1].as_f64();
            let mut words = vec![0u64; base_n.div_ceil(64)];
            for i in 0..base_n {
                if tomb_ids.contains(&join_id(hi[i], lo[i])) {
                    words[i >> 6] |= 1u64 << (i & 63);
                }
            }
            Some(Arc::new(words))
        } else {
            None
        };

        let base_vec = mt.columns[2].as_vector().expect("base vec");
        let b_hi = mt.columns[0].as_f64();
        let b_lo = mt.columns[1].as_f64();

        let (base_sel_opt, delta_sel_opt): (Option<Vec<u32>>, Option<Vec<u32>>) =
            if has_meta || has_dict {
                let cache = if has_dict {
                    Some(self.get_or_build_dict_cache())
                } else {
                    None
                };
                let empty_cache = SegmentDictCache::default();
                let b_cache = cache.as_ref().map_or(&empty_cache, |c| &c.base);
                let b_sel = self.eval_combined_filter_mmap(
                    mt,
                    b_cache,
                    query.meta_filter,
                    query.dict_filter,
                    tomb_bits_opt.as_deref().map(Vec::as_slice),
                )?;
                let d_sel = if let Some(d_mt) = delta_mt.filter(|d| d.rows() > 0) {
                    let d_cache = cache
                        .as_ref()
                        .and_then(|c| c.delta.as_ref())
                        .unwrap_or(&empty_cache);
                    Some(self.eval_combined_filter_mmap(
                        d_mt,
                        d_cache,
                        query.meta_filter,
                        query.dict_filter,
                        None,
                    )?)
                } else {
                    None
                };
                (Some(b_sel), d_sel)
            } else if let Some(tb) = &tomb_bits_opt {
                let mut live = Vec::with_capacity(base_n.saturating_sub(tomb_rows));
                for r in 0..base_n {
                    if (tb[r >> 6] >> (r & 63)) & 1 == 0 {
                        live.push(r as u32);
                    }
                }
                (Some(live), None)
            } else {
                (None, None)
            };

        let base_allowed = base_sel_opt.as_ref().map_or(base_n, Vec::len);
        let delta_allowed = match (delta_mt, &delta_sel_opt) {
            (Some(d), Some(sel)) if d.rows() > 0 => sel.len(),
            (Some(d), None) => d.rows(),
            _ => 0,
        };
        let filtered_rows = base_allowed + delta_allowed;

        let plan = plan_vector_search(&PlannerInput {
            total_rows: base_n,
            allowed_rows: base_allowed,
            dim: self.dim,
            k: vec_k,
            policy: query.policy,
            shape: ann.as_ref().map(|a| a.shape),
            has_bq1: ann.as_ref().is_some_and(|a| a.bq1.is_some()),
            has_sq4: ann.as_ref().is_some_and(|a| a.sq4.is_some()),
            has_sq8: ann.as_ref().is_some_and(|a| a.sq8.is_some()),
            has_hnsw: ann.as_ref().is_some_and(|a| a.hnsw.is_some()),
            hnsw_m: ann
                .as_ref()
                .and_then(|a| a.hnsw.as_ref())
                .map_or(16, |h| h.m()),
        });

        if k == 0 || filtered_rows == 0 {
            return Ok(HybridOutcome {
                hits: Vec::new(),
                plan,
                delta_scanned: delta_rows,
                filtered_rows,
            });
        }

        let id_to_logical_opt: Option<HashMap<u64, u32>> = if use_text {
            let mut id_to_logical: HashMap<u64, u32> = HashMap::with_capacity(filtered_rows);
            match &base_sel_opt {
                Some(sel) => {
                    for &r in sel {
                        id_to_logical.insert(join_id(b_hi[r as usize], b_lo[r as usize]), r);
                    }
                }
                None => {
                    for r in 0..base_n {
                        id_to_logical.insert(join_id(b_hi[r], b_lo[r]), r as u32);
                    }
                }
            }
            if let Some(d_mt) = delta_mt.filter(|d| d.rows() > 0) {
                let d_hi = d_mt.columns[0].as_f64();
                let d_lo = d_mt.columns[1].as_f64();
                match &delta_sel_opt {
                    Some(sel) => {
                        for &r in sel {
                            let lpos = (base_n + r as usize) as u32;
                            id_to_logical.insert(join_id(d_hi[r as usize], d_lo[r as usize]), lpos);
                        }
                    }
                    None => {
                        for r in 0..d_mt.rows() {
                            let lpos = (base_n + r) as u32;
                            id_to_logical.insert(join_id(d_hi[r], d_lo[r]), lpos);
                        }
                    }
                }
            }
            Some(id_to_logical)
        } else {
            None
        };

        let base_hits = self.run_mmap_base_with_sel(
            base_vec,
            b_hi,
            b_lo,
            base_n,
            query.vector,
            vec_k,
            &plan,
            ann.as_deref(),
            base_sel_opt,
        )?;

        let delta_hits = if let Some(d_mt) = delta_mt.filter(|d| d.rows() > 0) {
            let d_vec = d_mt.columns[2].as_vector().expect("delta vec");
            let d_hi = d_mt.columns[0].as_f64();
            let d_lo = d_mt.columns[1].as_f64();
            let req = NearestK {
                vector_col: 2,
                query: query.vector.to_vec(),
                k: vec_k,
                metric: self.metric,
                filter: delta_sel_opt,
            };
            self.run_mmap_nearest(d_vec, d_mt.rows(), &req)?
                .into_iter()
                .map(|nb| {
                    let r = nb.row as usize;
                    (
                        base_n + r,
                        Hit {
                            id: join_id(d_hi[r], d_lo[r]),
                            distance: nb.distance,
                        },
                    )
                })
                .collect()
        } else {
            Vec::new()
        };

        let vec_merged = merge_segment_hits(base_hits, delta_hits, vec_k);
        if !use_text {
            let hits = vec_merged
                .into_iter()
                .enumerate()
                .map(|(i, h)| HybridHit {
                    id: h.id,
                    rrf_score: 0.0,
                    vector_distance: h.distance,
                    bm25_score: 0.0,
                    fts_matched: false,
                    vector_rank: Some(i + 1),
                    bm25_rank: None,
                    fts_rank: None,
                })
                .collect();
            return Ok(HybridOutcome {
                hits,
                plan,
                delta_scanned: delta_rows,
                filtered_rows,
            });
        }

        let id_to_logical = id_to_logical_opt.expect("built when use_text");
        let t_idx = text_idx.unwrap();
        let tq = text_q.unwrap();
        let bm25_ext = t_idx.score_bm25_with(tq, |id| id_to_logical.contains_key(&id));
        let mut bm25_logical: Vec<(u32, f64)> = bm25_ext
            .into_iter()
            .filter_map(|(id, s)| id_to_logical.get(&id).map(|&lp| (lp, s)))
            .collect();
        bm25_logical.sort_unstable_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));

        let fts_all_logical: Vec<u32> = t_idx
            .fts_match_with(tq, MatchMode::All, |id| id_to_logical.contains_key(&id))
            .into_iter()
            .filter_map(|id| id_to_logical.get(&id).copied())
            .collect();
        let fts_any_set: HashSet<u32> = t_idx
            .fts_match_with(tq, MatchMode::Any, |id| id_to_logical.contains_key(&id))
            .into_iter()
            .filter_map(|id| id_to_logical.get(&id).copied())
            .collect();
        let vec_logical: Vec<(u32, f64)> = vec_merged
            .into_iter()
            .filter_map(|h| id_to_logical.get(&h.id).map(|&lp| (lp, h.distance)))
            .collect();

        let d_hi_opt = delta_mt.map(|d| d.columns[0].as_f64());
        let d_lo_opt = delta_mt.map(|d| d.columns[1].as_f64());
        let d_vec_opt = delta_mt.and_then(|d| d.columns[2].as_vector());
        let mut row_scratch = vec![0.0f32; self.dim];
        let fused = fuse_rrf_3way(
            &bm25_logical,
            &fts_all_logical,
            &vec_logical,
            query.rrf,
            k,
            |lpos| {
                let lp = lpos as usize;
                if lp < base_n {
                    base_vec.read_row_into(lp, &mut row_scratch);
                } else {
                    d_vec_opt
                        .expect("delta vec")
                        .read_row_into(lp - base_n, &mut row_scratch);
                }
                exact_vector_distance(self.metric, &row_scratch, query.vector)
            },
        );
        let hits = fused
            .into_iter()
            .map(|rh| {
                let lp = rh.row as usize;
                let id = if lp < base_n {
                    join_id(b_hi[lp], b_lo[lp])
                } else {
                    let dr = lp - base_n;
                    join_id(
                        d_hi_opt.expect("delta hi")[dr],
                        d_lo_opt.expect("delta lo")[dr],
                    )
                };
                HybridHit {
                    id,
                    rrf_score: rh.rrf_score,
                    vector_distance: rh.vector_distance,
                    bm25_score: rh.bm25_score,
                    fts_matched: fts_any_set.contains(&rh.row),
                    vector_rank: rh.vector_rank,
                    bm25_rank: rh.bm25_rank,
                    fts_rank: rh.fts_rank,
                }
            })
            .collect();
        Ok(HybridOutcome {
            hits,
            plan,
            delta_scanned: delta_rows,
            filtered_rows,
        })
    }
}
