//! rulite-sql — L3 SQL frontend (roadmap L3, issue #3).
//!
//! SQL is a frontend, never an engine (the roadmap's one architectural
//! rule): this crate parses SQL text with `sqlparser-rs` and compiles
//! the supported subset DOWN to the existing execution machinery —
//! the frame predicate types (`rulite_frames::Pred`), the Phase-1
//! multi-predicate kernel (`filter_agg_multi`), the L1 dictionary
//! code columns + `filter_agg_in`, the Phase-1 exact
//! `count_distinct` kernel, and the L2 `hash_join_pairs` +
//! `gather_f64` / `agg_over_indices` kernels. There is no second
//! execution path: selection, aggregation, grouping and joining all
//! run through those kernels; this crate only resolves names,
//! dictionaries and presentation (projection, ORDER BY, LIMIT).
//!
//! # Supported subset (exactly)
//! - `CREATE TABLE name (col TYPE, ...)` — TYPE ∈ INTEGER/REAL/
//!   FLOAT/DOUBLE/NUMERIC (stored f64) or TEXT/VARCHAR/CHAR.
//! - `INSERT INTO t [(cols)] VALUES (...), (...)` — numeric and
//!   string literals only.
//! - `SELECT` over one table, or two tables with a single inner
//!   equi-join (`JOIN ... ON a.x = b.y`):
//!   - projection: column refs, `*`, and aggregates COUNT(*),
//!     COUNT(col), COUNT(DISTINCT col), SUM/MIN/MAX/AVG(col),
//!     with optional aliases;
//!   - statistical aggregates backed by `rulite-stats` (Sterbenz-shift
//!     exact streaming central moments, numeric-only):
//!     `STDDEV` / `STDDEV_SAMP` (`ddof = 1`), `STDDEV_POP` (`ddof = 0`),
//!     `VARIANCE` / `VAR_SAMP` (`ddof = 1`), `VAR_POP` (`ddof = 0`),
//!     `SKEWNESS` (population skewness, `n >= 3`), and
//!     `KURTOSIS` (population excess kurtosis, `n >= 4`).
//!     SQL NULL convention for undefined moments: empty selections,
//!     `ddof >= n` (singleton sample stddev/variance),
//!     `InsufficientSamples` (`n < 3` skewness, `n < 4` kurtosis), and
//!     `ZeroVariance` (constant column skewness/kurtosis) return `NULL`;
//!     `NaN`, `±inf`, and overflow fail closed with `SqlError::Type`;
//!   - F4: `APPROX_COUNT_DISTINCT(col)` — an explicitly-named
//!     APPROXIMATE aggregate (HyperLogLog estimate, measured <2%
//!     relative error at 1M rows). It is not part of the exact
//!     parity suite and never substitutes for COUNT(DISTINCT ...):
//!     the two names route to different kernels by construction;
//!   - `APPROX_QUANTILE(col, q)` — explicitly-named APPROXIMATE
//!     quantile aggregate backed by `rulite-zonemap::TDigest`
//!     (default compression `100`, numeric-only). Fails closed on
//!     non-finite `q`, `q < 0.0 || q > 1.0`, invalid/non-numeric
//!     literal `q`, `NaN` column data, or empty input selection
//!     (0 matching rows; `GROUP BY` with 0 matching groups returns 0 rows);
//!   - WHERE: AND-composition of comparisons between a column
//!     and a literal (=, !=, <>, <, <=, >, >=), `col IN
//!     (literals)`, and `col BETWEEN a AND b` — on numeric and
//!     TEXT columns (TEXT equality/IN via dictionary codes, L1
//!     semantics);
//!   - GROUP BY over one or more numeric or TEXT columns;
//!   - ORDER BY (column refs / output aliases, ASC/DESC) and
//!     LIMIT/OFFSET over the grouped/aggregated/row output;
//!   - SELECT DISTINCT over row output.
//! - `EXPLAIN [QUERY PLAN] <SELECT ...>` — returns deterministic
//!   two-column `(step, detail)` plan rows reflecting the exact
//!   execution path (SCAN, JOIN, FILTER, GROUP_BY, AGGREGATE,
//!   PROJECTION, DISTINCT, ORDER_BY, LIMIT) without scanning row data;
//!   unsupported `EXPLAIN` modifiers (`ANALYZE`, `VERBOSE`, `ESTIMATE`,
//!   `FORMAT`, options, `DESC`/`DESCRIBE`, non-`SELECT` statements) and
//!   unsupported inner SQL constructs fail closed with typed errors.
//! - `UPDATE t SET col = literal [, ...] [WHERE ...]` and
//!   `DELETE FROM t [WHERE ...]` with the same WHERE subset,
//!   executed as snapshot rebuilds — the Phase-4 store's U/D model.
//!
//! # Everything else is a typed UNSUPPORTED error
//! Subqueries, CTEs, OR, NOT, LIKE, IS NULL, HAVING, set operations,
//! window functions, outer/cross/multi-way/non-equality joins,
//! expressions beyond column refs and literals, scalar functions
//! other than the supported aggregates, NULL literals (columns store no
//! NULLs; NULL appears only as the result of an aggregate over an
//! empty selection or undefined statistical moment, as documented above),
//! DDL beyond CREATE TABLE.
//! An unsupported construct NEVER produces a silent wrong result.
//!
//! # Float exactness
//! Stored values follow the project convention (integer-valued f64,
//! sums < 2^53), so SUM/COUNT/MIN/MAX are bit-exact vs SQLite and
//! AVG — an exact integer sum divided by the count in both engines —
//! is bit-exact too. Non-integer data would make AVG (and SUM over
//! gathered join columns) order-sensitive in ANY engine; the parity
//! suite therefore uses integer-valued data, as the whole project
//! does.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rulite_columns::TextColumn;
use rulite_frames::Pred;
use rulite_kernels::{
    agg_over_indices, approx_count_distinct, count_distinct, filter_agg_in, filter_agg_multi,
    gather_f64, hash_join_pairs, AggSet, PredSpec,
};
use rulite_stats::{Moments, StatsError};
use rulite_zonemap::{TDigest, TDigestError};
use sqlparser::ast::*;
use sqlparser::dialect::SQLiteDialect;
use sqlparser::parser::Parser;

pub mod render;
pub use render::{render_select_query, render_table_ddl, RenderDialect, RenderedSql};

// ---------------------------------------------------------------------------
// Values, errors, schema
// ---------------------------------------------------------------------------

/// One result value. NULL exists only as an aggregate result over an
/// empty selection (SQLite semantics); stored columns hold no NULLs.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Num(f64),
    Text(String),
    Null,
}

/// Maximum integer magnitude exactly representable in IEEE-754 `f64` (`2^53`).
pub(crate) const MAX_EXACT_INT_F64: f64 = 9_007_199_254_740_992.0;

fn canonical_f64_bits(n: f64) -> u64 {
    if n.is_nan() {
        f64::NAN.to_bits()
    } else if n == 0.0 {
        0.0f64.to_bits()
    } else {
        n.to_bits()
    }
}

fn cmp_f64_total(a: f64, b: f64) -> std::cmp::Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => std::cmp::Ordering::Equal,
        (true, false) => std::cmp::Ordering::Greater,
        (false, true) => std::cmp::Ordering::Less,
        (false, false) => {
            let ca = if a == 0.0 { 0.0 } else { a };
            let cb = if b == 0.0 { 0.0 } else { b };
            ca.total_cmp(&cb)
        }
    }
}

impl Value {
    fn cmp_key(&self, other: &Value) -> std::cmp::Ordering {
        use std::cmp::Ordering::*;
        match (self, other) {
            (Value::Null, Value::Null) => Equal,
            (Value::Null, _) => Less,
            (_, Value::Null) => Greater,
            (Value::Num(a), Value::Num(b)) => cmp_f64_total(*a, *b),
            (Value::Text(a), Value::Text(b)) => a.cmp(b),
            // SQLite type ordering: numbers sort before text.
            (Value::Num(_), Value::Text(_)) => Less,
            (Value::Text(_), Value::Num(_)) => Greater,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SqlError {
    /// The construct is valid SQL but outside the L3 subset. The
    /// message names the construct. This is the roadmap contract:
    /// a clear typed error, never a silent wrong result.
    Unsupported(String),
    /// The SQL text did not parse.
    Parse(String),
    /// Unknown table/column, duplicate object, arity mismatch.
    Schema(String),
    /// Literal/column type mismatch (e.g. SUM over a TEXT column).
    Type(String),
}

impl std::fmt::Display for SqlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SqlError::Unsupported(what) => write!(f, "UNSUPPORTED (L3 subset): {what}"),
            SqlError::Parse(m) => write!(f, "parse error: {m}"),
            SqlError::Schema(m) => write!(f, "schema error: {m}"),
            SqlError::Type(m) => write!(f, "type error: {m}"),
        }
    }
}
impl std::error::Error for SqlError {}
pub type Result<T> = std::result::Result<T, SqlError>;

/// One GROUP BY group: the group's key values plus the logical
/// row refs `(scope slot, row index)` that belong to it.
type GroupRows = (Vec<Value>, Vec<(usize, usize)>);

fn unsupported<T>(what: impl Into<String>) -> Result<T> {
    Err(SqlError::Unsupported(what.into()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ColTy {
    Num,
    Text,
}

#[derive(Clone, Debug)]
enum ColData {
    Num(Vec<f64>),
    Txt(TextColumn),
}

impl ColData {
    fn len(&self) -> usize {
        match self {
            ColData::Num(v) => v.len(),
            ColData::Txt(t) => t.len(),
        }
    }
    /// Numeric view: TEXT columns expose dictionary codes (L1).
    fn as_f64(&self) -> &[f64] {
        match self {
            ColData::Num(v) => v,
            ColData::Txt(t) => &t.codes,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Table {
    pub name: String,
    pub cols: Vec<(String, ColTy)>,
    data: Vec<ColData>,
}

impl Table {
    pub fn rows(&self) -> usize {
        self.data.first().map(|c| c.len()).unwrap_or(0)
    }
    fn col_index(&self, name: &str) -> Option<usize> {
        self.cols
            .iter()
            .position(|(n, _)| n.eq_ignore_ascii_case(name))
    }
    fn value(&self, col: usize, row: usize) -> Value {
        match &self.data[col] {
            ColData::Num(v) => Value::Num(v[row]),
            ColData::Txt(t) => Value::Text(t.value_at(row).to_string()),
        }
    }
}

/// Maximum number of parsed `SELECT` ASTs retained per [`SqlDb`].
const MAX_AST_CACHE: usize = 64;
/// Maximum SQL byte length eligible for AST caching (avoids retaining huge query text).
const MAX_CACHED_SQL_BYTES: usize = 4_096;

/// The database: an ordered catalog of tables held as SoA columns
/// (numeric f64 columns and dictionary-encoded TEXT columns — the
/// same storage types as the rest of rulite).
#[derive(Default)]
pub struct SqlDb {
    tables: Vec<Table>,
    /// Bounded LRU cache of syntax-only `SELECT` ASTs (independent of schema/data).
    ast_cache: HashMap<String, (Arc<Statement>, u64)>,
    ast_clock: u64,
}

impl SqlDb {
    pub fn new() -> SqlDb {
        SqlDb::default()
    }
    /// Directly load a numeric (`f64`) table from columnar slices without
    /// formatting or parsing SQL `INSERT` text.
    ///
    /// Fails with [`SqlError::Schema`] on an empty/duplicate table name,
    /// empty column list, empty/duplicate column names (ASCII
    /// case-insensitive), or mismatched column lengths.
    pub fn load_table_f64(&mut self, name: &str, cols: &[(&str, &[f64])]) -> Result<()> {
        if name.is_empty() {
            return Err(SqlError::Schema("empty table name".into()));
        }
        if cols.is_empty() {
            return Err(SqlError::Schema(
                "table must have at least one column".into(),
            ));
        }
        if self.table(name).is_some() {
            return Err(SqlError::Schema(format!("table {name} already exists")));
        }
        let expected_len = cols[0].1.len();
        let mut seen = HashSet::with_capacity(cols.len());
        let mut schema = Vec::with_capacity(cols.len());
        let mut data = Vec::with_capacity(cols.len());
        for &(cname, values) in cols {
            if cname.is_empty() {
                return Err(SqlError::Schema("empty column name".into()));
            }
            if !seen.insert(cname.to_ascii_lowercase()) {
                return Err(SqlError::Schema(format!("duplicate column {cname}")));
            }
            if values.len() != expected_len {
                return Err(SqlError::Schema(format!(
                    "column {cname} has {} rows, expected {expected_len}",
                    values.len()
                )));
            }
            schema.push((cname.to_string(), ColTy::Num));
            data.push(ColData::Num(values.to_vec()));
        }
        self.tables.push(Table {
            name: name.to_string(),
            cols: schema,
            data,
        });
        Ok(())
    }
    pub fn table(&self, name: &str) -> Option<&Table> {
        self.tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
    }
    fn table_mut(&mut self, name: &str) -> Option<&mut Table> {
        self.tables
            .iter_mut()
            .find(|t| t.name.eq_ignore_ascii_case(name))
    }
    pub fn table_names(&self) -> Vec<String> {
        self.tables.iter().map(|t| t.name.clone()).collect()
    }
}

/// What a statement produced: result rows for SELECT, an affected-row
/// count for INSERT/UPDATE/DELETE, nothing for CREATE TABLE.
#[derive(Clone, Debug, PartialEq)]
pub enum ExecResult {
    Rows(Vec<Vec<Value>>),
    Affected(usize),
    Ok,
}

// ---------------------------------------------------------------------------
// Literals and identifiers
// ---------------------------------------------------------------------------

enum Lit {
    Num(f64),
    Text(String),
}

fn literal(expr: &Expr) -> Result<Lit> {
    match expr {
        Expr::Value(v) => match &v.value {
            SqlValue::Number(s, _) => {
                let n = s
                    .parse::<f64>()
                    .map_err(|_| SqlError::Parse(format!("bad number literal {s}")))?;
                if !n.is_finite() {
                    return Err(SqlError::Parse(format!("non-finite number literal {s}")));
                }
                Ok(Lit::Num(n))
            }
            SqlValue::SingleQuotedString(s) => Ok(Lit::Text(s.clone())),
            SqlValue::Null => unsupported("NULL literal (L3 columns store no NULLs)"),
            other => unsupported(format!("literal {other}")),
        },
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match literal(expr)? {
            Lit::Num(n) => Ok(Lit::Num(-n)),
            Lit::Text(_) => Err(SqlError::Type("cannot negate a string literal".into())),
        },
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr,
        } => literal(expr),
        other => unsupported(format!(
            "expression `{other}` (only literals and column refs are supported)"
        )),
    }
}

type SqlValue = sqlparser::ast::Value;

fn part_string(p: &ObjectNamePart) -> String {
    match p {
        ObjectNamePart::Identifier(i) => i.value.clone(),
        ObjectNamePart::Function(f) => f.to_string(),
    }
}

/// A resolved column: index into the query's table list + column idx.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct ColRef {
    table: usize,
    col: usize,
}

struct Scope<'a> {
    /// (qualifier name — table name or alias, table)
    tables: Vec<(String, &'a Table)>,
}

impl<'a> Scope<'a> {
    fn resolve(&self, name: &ObjectName) -> Result<ColRef> {
        let parts: Vec<String> = name.0.iter().map(part_string).collect();
        match parts.len() {
            1 => {
                let mut found: Option<ColRef> = None;
                for (ti, (_, t)) in self.tables.iter().enumerate() {
                    if let Some(ci) = t.col_index(&parts[0]) {
                        if found.is_some() {
                            return Err(SqlError::Schema(format!("ambiguous column {}", parts[0])));
                        }
                        found = Some(ColRef { table: ti, col: ci });
                    }
                }
                found.ok_or_else(|| SqlError::Schema(format!("no such column: {}", parts[0])))
            }
            2 => {
                for (ti, (qual, t)) in self.tables.iter().enumerate() {
                    if qual.eq_ignore_ascii_case(&parts[0]) {
                        return t
                            .col_index(&parts[1])
                            .map(|ci| ColRef { table: ti, col: ci })
                            .ok_or_else(|| {
                                SqlError::Schema(format!(
                                    "no such column: {}.{}",
                                    parts[0], parts[1]
                                ))
                            });
                    }
                }
                Err(SqlError::Schema(format!(
                    "no such table qualifier: {}",
                    parts[0]
                )))
            }
            _ => unsupported(format!("qualified name {name} (at most table.column)")),
        }
    }
    fn ty(&self, c: ColRef) -> ColTy {
        self.tables[c.table].1.cols[c.col].1
    }
    fn data(&self, c: ColRef) -> &'a ColData {
        &self.tables[c.table].1.data[c.col]
    }
    /// Value of column `c` at joined-row `lr` = (left row, right row).
    fn value_at(&self, c: ColRef, lr: (usize, usize)) -> Value {
        let row = if c.table == 0 { lr.0 } else { lr.1 };
        self.tables[c.table].1.value(c.col, row)
    }
    fn f64_at(&self, c: ColRef, lr: (usize, usize)) -> f64 {
        let row = if c.table == 0 { lr.0 } else { lr.1 };
        self.data(c).as_f64()[row]
    }
}

fn expr_colref(expr: &Expr, scope: &Scope) -> Result<ColRef> {
    match expr {
        Expr::Identifier(id) => {
            scope.resolve(&ObjectName(vec![ObjectNamePart::Identifier(id.clone())]))
        }
        Expr::CompoundIdentifier(parts) => {
            let name = ObjectName(
                parts
                    .iter()
                    .cloned()
                    .map(ObjectNamePart::Identifier)
                    .collect(),
            );
            scope.resolve(&name)
        }
        other => unsupported(format!(
            "expression `{other}` (only column refs are supported here)"
        )),
    }
}

// ---------------------------------------------------------------------------
// WHERE — AND of comparisons / IN / BETWEEN
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CmpOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    fn flip(self) -> CmpOp {
        match self {
            CmpOp::Eq => CmpOp::Eq,
            CmpOp::Ne => CmpOp::Ne,
            CmpOp::Lt => CmpOp::Gt,
            CmpOp::Le => CmpOp::Ge,
            CmpOp::Gt => CmpOp::Lt,
            CmpOp::Ge => CmpOp::Le,
        }
    }
    fn pred(self) -> Option<Pred> {
        match self {
            CmpOp::Eq => Some(Pred::Eq),
            CmpOp::Lt => Some(Pred::Lt),
            CmpOp::Le => Some(Pred::Le),
            CmpOp::Gt => Some(Pred::Gt),
            CmpOp::Ge => Some(Pred::Ge),
            CmpOp::Ne => None, // frames have no Ne; evaluated as !Eq
        }
    }
    fn apply_num(self, v: f64, t: f64) -> bool {
        match self.pred() {
            Some(p) => p.apply(v, t),
            None => v != t,
        }
    }
    fn apply_str(self, v: &str, t: &str) -> bool {
        match self {
            CmpOp::Eq => v == t,
            CmpOp::Ne => v != t,
            CmpOp::Lt => v < t,
            CmpOp::Le => v <= t,
            CmpOp::Gt => v > t,
            CmpOp::Ge => v >= t,
        }
    }
}

enum Conj {
    Cmp { col: ColRef, op: CmpOp, lit: Lit },
    In { col: ColRef, lits: Vec<Lit> },
    Between { col: ColRef, lo: Lit, hi: Lit },
}

fn parse_where(expr: &Expr, scope: &Scope) -> Result<Vec<Conj>> {
    match expr {
        Expr::BinaryOp { left, op: BinaryOperator::And, right } => {
            let mut v = parse_where(left, scope)?;
            v.extend(parse_where(right, scope)?);
            Ok(v)
        }
        Expr::BinaryOp { op: BinaryOperator::Or, .. } => {
            unsupported("OR in WHERE (AND-composition only in the L3 subset)")
        }
        Expr::BinaryOp { left, op, right } => {
            let cmp = match op {
                BinaryOperator::Eq => CmpOp::Eq,
                BinaryOperator::NotEq => CmpOp::Ne,
                BinaryOperator::Lt => CmpOp::Lt,
                BinaryOperator::LtEq => CmpOp::Le,
                BinaryOperator::Gt => CmpOp::Gt,
                BinaryOperator::GtEq => CmpOp::Ge,
                other => return unsupported(format!("operator {other} in WHERE")),
            };
            // column OP literal, or literal OP column (flip).
            if let Ok(col) = expr_colref(left, scope) {
                let lit = literal(right)?;
                check_lit_ty(scope, col, &lit)?;
                return Ok(vec![Conj::Cmp { col, op: cmp, lit }]);
            }
            if let Ok(col) = expr_colref(right, scope) {
                let lit = literal(left)?;
                check_lit_ty(scope, col, &lit)?;
                return Ok(vec![Conj::Cmp { col, op: cmp.flip(), lit }]);
            }
            // Distinguish column-vs-column from junk for a precise error.
            if matches!(&**left, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
                && matches!(&**right, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
            {
                return unsupported("column-to-column comparison in WHERE (only the JOIN ON equality compares two columns)");
            }
            unsupported(format!("WHERE predicate `{expr}` (expected column <op> literal)"))
        }
        Expr::In { expr, target, negated, .. } => {
            let list = match target {
                InTarget::List(list) => list,
                InTarget::Subquery(_) => return unsupported("subquery in WHERE"),
                other => return unsupported(format!("IN {other} (only a literal list is in the L3 subset)")),
            };
            if *negated {
                return unsupported("NOT IN (outside the L3 subset)");
            }
            let col = expr_colref(expr, scope)?;
            let mut lits = Vec::new();
            for e in list {
                let lit = literal(e)?;
                check_lit_ty(scope, col, &lit)?;
                lits.push(lit);
            }
            Ok(vec![Conj::In { col, lits }])
        }
        Expr::Between { expr, negated, low, high } => {
            if *negated {
                return unsupported("NOT BETWEEN (outside the L3 subset)");
            }
            let col = expr_colref(expr, scope)?;
            let lo = literal(low)?;
            let hi = literal(high)?;
            check_lit_ty(scope, col, &lo)?;
            check_lit_ty(scope, col, &hi)?;
            Ok(vec![Conj::Between { col, lo, hi }])
        }
        Expr::Like { .. } | Expr::ILike { .. } => {
            unsupported("LIKE pattern matching on TEXT (out of L1/L3 scope: dictionary codes carry no substring structure)")
        }
        Expr::IsNull(_) | Expr::IsNotNull(_) => {
            unsupported("IS [NOT] NULL (L3 columns store no NULLs)")
        }
        Expr::UnaryOp { op: UnaryOperator::Not, .. } => unsupported("NOT in WHERE"),
        Expr::Exists { .. } | Expr::Subquery(_) => {
            unsupported("subquery in WHERE")
        }
        other => unsupported(format!("WHERE predicate `{other}`")),
    }
}

fn check_lit_ty(scope: &Scope, col: ColRef, lit: &Lit) -> Result<()> {
    match (scope.ty(col), lit) {
        (ColTy::Num, Lit::Num(_)) | (ColTy::Text, Lit::Text(_)) => Ok(()),
        (ColTy::Num, Lit::Text(_)) => Err(SqlError::Type(
            "string literal compared with a numeric column".into(),
        )),
        (ColTy::Text, Lit::Num(_)) => Err(SqlError::Type(
            "numeric literal compared with a TEXT column".into(),
        )),
    }
}

impl Conj {
    fn matches(&self, scope: &Scope, lr: (usize, usize)) -> bool {
        match self {
            Conj::Cmp { col, op, lit } => match lit {
                Lit::Num(t) => op.apply_num(scope.f64_at(*col, lr), *t),
                Lit::Text(t) => match scope.value_at(*col, lr) {
                    Value::Text(v) => op.apply_str(&v, t),
                    _ => unreachable!("type-checked"),
                },
            },
            Conj::In { col, lits } => lits.iter().any(|lit| match lit {
                Lit::Num(t) => scope.f64_at(*col, lr) == *t,
                Lit::Text(t) => matches!(scope.value_at(*col, lr), Value::Text(v) if v == *t),
            }),
            Conj::Between { col, lo, hi } => match (lo, hi) {
                (Lit::Num(a), Lit::Num(b)) => {
                    let v = scope.f64_at(*col, lr);
                    v >= *a && v <= *b
                }
                (Lit::Text(a), Lit::Text(b)) => match scope.value_at(*col, lr) {
                    Value::Text(v) => v >= *a && v <= *b,
                    _ => unreachable!("type-checked"),
                },
                _ => unreachable!("type-checked"),
            },
        }
    }
}

// ---------------------------------------------------------------------------
// SELECT — projection, aggregates, grouping
// ---------------------------------------------------------------------------

/// Default compression parameter for `APPROX_QUANTILE(col, q)` (`rulite-zonemap::TDigest`).
const DEFAULT_TDIGEST_COMPRESSION: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AggFn {
    Count,
    Sum,
    Min,
    Max,
    Avg,
    /// F4: APPROX_COUNT_DISTINCT(col) — the HyperLogLog ESTIMATE.
    /// Deliberately a separate variant from Count+distinct: the
    /// exact `COUNT(DISTINCT col)` path (`count_distinct`) never
    /// routes here and this variant never routes there.
    ApproxCountDistinct,
    /// Statistical aggregates backed by `rulite-stats::Moments` (Sterbenz-shift exactness).
    StddevSamp,
    StddevPop,
    VarSamp,
    VarPop,
    Skewness,
    Kurtosis,
    /// Approximate quantile backed by `rulite-zonemap::TDigest`.
    /// Carries canonical IEEE-754 bits of a validated finite `q` in `[0.0, 1.0]`.
    ApproxQuantile(u64),
}

impl AggFn {
    fn is_classic(self) -> bool {
        matches!(
            self,
            AggFn::Count | AggFn::Sum | AggFn::Min | AggFn::Max | AggFn::Avg
        )
    }

    fn is_stats(self) -> bool {
        matches!(
            self,
            AggFn::StddevSamp
                | AggFn::StddevPop
                | AggFn::VarSamp
                | AggFn::VarPop
                | AggFn::Skewness
                | AggFn::Kurtosis
        )
    }

    fn sql_name(self) -> &'static str {
        match self {
            AggFn::Count => "COUNT",
            AggFn::Sum => "SUM",
            AggFn::Min => "MIN",
            AggFn::Max => "MAX",
            AggFn::Avg => "AVG",
            AggFn::ApproxCountDistinct => "APPROX_COUNT_DISTINCT",
            AggFn::StddevSamp => "STDDEV_SAMP",
            AggFn::StddevPop => "STDDEV_POP",
            AggFn::VarSamp => "VAR_SAMP",
            AggFn::VarPop => "VAR_POP",
            AggFn::Skewness => "SKEWNESS",
            AggFn::Kurtosis => "KURTOSIS",
            AggFn::ApproxQuantile(_) => "APPROX_QUANTILE",
        }
    }

    fn eval_moments(self, res: std::result::Result<Moments, StatsError>) -> Result<Value> {
        let m = match res {
            Ok(m) => m,
            // Standard SQL convention: aggregate over 0 rows returns NULL.
            Err(StatsError::Empty) => return Ok(Value::Null),
            // NaN, ±inf, overflow, and invalid accumulators fail closed.
            Err(e) => return Err(SqlError::Type(e.to_string())),
        };
        let stat = match self {
            AggFn::StddevSamp => m.sample_stddev(),
            AggFn::StddevPop => m.stddev(),
            AggFn::VarSamp => m.sample_variance(),
            AggFn::VarPop => m.variance(),
            AggFn::Skewness => m.skewness(),
            AggFn::Kurtosis => m.excess_kurtosis(),
            _ => unreachable!("eval_moments called on non-stats aggregate"),
        };
        match stat {
            Ok(v) => Ok(Value::Num(v)),
            // Standard SQL convention (Postgres/DuckDB/DataFusion): undefined
            // moments (singleton sample stddev/var, n < 3 skewness, n < 4 kurtosis,
            // zero-variance constant column skewness/kurtosis) yield NULL.
            Err(
                StatsError::Empty
                | StatsError::InvalidDdof { .. }
                | StatsError::InsufficientSamples { .. }
                | StatsError::ZeroVariance,
            ) => Ok(Value::Null),
            Err(e) => Err(SqlError::Type(e.to_string())),
        }
    }
}

#[derive(Clone, Debug)]
enum Proj {
    Col(ColRef),
    Agg {
        func: AggFn,
        arg: Option<ColRef>,
        distinct: bool,
    },
    Star,
}

struct ProjItem {
    proj: Proj,
    alias: Option<String>,
}

fn parse_projection(items: &[SelectItem], scope: &Scope) -> Result<Vec<ProjItem>> {
    let mut out = Vec::new();
    for item in items {
        match item {
            SelectItem::UnnamedExpr(e) => out.push(ProjItem {
                proj: parse_proj_expr(e, scope)?,
                alias: None,
            }),
            SelectItem::ExprWithAlias { expr, alias } => out.push(ProjItem {
                proj: parse_proj_expr(expr, scope)?,
                alias: Some(alias.value.clone()),
            }),
            SelectItem::Wildcard(opts) => {
                if opts.opt_ilike.is_some()
                    || opts.opt_exclude.is_some()
                    || opts.opt_except.is_some()
                    || opts.opt_replace.is_some()
                    || opts.opt_rename.is_some()
                    || opts.opt_alias.is_some()
                {
                    return unsupported("SELECT * modifier");
                }
                out.push(ProjItem {
                    proj: Proj::Star,
                    alias: None,
                });
            }
            SelectItem::QualifiedWildcard(_, _) => {
                return unsupported("qualified wildcard (t.*) in SELECT");
            }
            SelectItem::ExprWithAliases { .. } => {
                return unsupported("multi-alias projection (expr AS (a, b)) in SELECT");
            }
        }
    }
    Ok(out)
}

fn parse_proj_expr(e: &Expr, scope: &Scope) -> Result<Proj> {
    match e {
        Expr::Function(f) => {
            let fname = f
                .name
                .0
                .last()
                .map(|p| part_string(p).to_uppercase())
                .unwrap_or_default();
            let func = match fname.as_str() {
                "COUNT" => AggFn::Count,
                "SUM" => AggFn::Sum,
                "MIN" => AggFn::Min,
                "MAX" => AggFn::Max,
                "AVG" => AggFn::Avg,
                // F4: explicitly-named APPROXIMATE aggregate. The
                // name itself carries the approximation — there is
                // no spelling of this that looks exact.
                "APPROX_COUNT_DISTINCT" => AggFn::ApproxCountDistinct,
                "STDDEV" | "STDDEV_SAMP" => AggFn::StddevSamp,
                "STDDEV_POP" => AggFn::StddevPop,
                "VARIANCE" | "VAR_SAMP" => AggFn::VarSamp,
                "VAR_POP" => AggFn::VarPop,
                "SKEWNESS" => AggFn::Skewness,
                "KURTOSIS" => AggFn::Kurtosis,
                "APPROX_QUANTILE" => AggFn::ApproxQuantile(0),
                _ => return unsupported(format!("function {fname}() (supported: COUNT/SUM/MIN/MAX/AVG, STDDEV[_SAMP|_POP], VARIANCE/VAR_SAMP/VAR_POP, SKEWNESS, KURTOSIS, APPROX_COUNT_DISTINCT, APPROX_QUANTILE)")),
            };
            if f.over.is_some() {
                return unsupported(format!(
                    "window function {fname}() OVER (...) (window functions are deferred post-L3)"
                ));
            }
            if f.filter.is_some()
                || !f.within_group.is_empty()
                || f.null_treatment.is_some()
                || f.uses_odbc_syntax
                || !matches!(f.parameters, FunctionArguments::None)
            {
                return unsupported(format!("function modifier on {fname}()"));
            }
            let args: Vec<&Expr> = match &f.args {
                FunctionArguments::None => Vec::new(),
                FunctionArguments::Subquery(_) => {
                    return unsupported("subquery as function argument")
                }
                FunctionArguments::List(l) => {
                    if !l.clauses.is_empty() {
                        return unsupported(format!("argument clause inside {fname}()"));
                    }
                    if l.duplicate_treatment == Some(DuplicateTreatment::Distinct)
                        && func != AggFn::Count
                    {
                        return unsupported(format!(
                            "{fname}(DISTINCT ...) (only COUNT DISTINCT is in the subset)"
                        ));
                    }
                    let mut v = Vec::new();
                    for a in &l.args {
                        let fae = match a {
                            FunctionArg::Unnamed(e) => e,
                            FunctionArg::ExprNamed { arg, .. } => arg,
                            FunctionArg::Named { arg, .. } => arg,
                        };
                        match fae {
                            FunctionArgExpr::Expr(e2) => v.push(e2),
                            FunctionArgExpr::Wildcard => {
                                if func == AggFn::Count {
                                    return Ok(Proj::Agg {
                                        func,
                                        arg: None,
                                        distinct: false,
                                    });
                                }
                                return unsupported(format!("{fname}(*)"));
                            }
                            other => return unsupported(format!("function argument `{other}`")),
                        }
                    }
                    v
                }
            };
            // COUNT(*) also arrives as Expr::Wildcard inside the list.
            if args.len() == 1 && matches!(args[0], Expr::Wildcard(_)) {
                if func == AggFn::Count {
                    return Ok(Proj::Agg {
                        func,
                        arg: None,
                        distinct: false,
                    });
                }
                return unsupported(format!("{fname}(*)"));
            }
            if matches!(func, AggFn::ApproxQuantile(_)) {
                if args.len() != 2 {
                    return Err(SqlError::Schema(
                        "APPROX_QUANTILE() takes exactly two arguments (col, q)".into(),
                    ));
                }
                let arg = expr_colref(args[0], scope)?;
                if scope.ty(arg) == ColTy::Text {
                    return Err(SqlError::Type(
                        "APPROX_QUANTILE over a TEXT column (numeric-only)".into(),
                    ));
                }
                let q = match literal(args[1])? {
                    Lit::Num(n) => {
                        if !n.is_finite() || !(0.0..=1.0).contains(&n) {
                            return Err(SqlError::Type(format!(
                                "APPROX_QUANTILE quantile {n} must be finite and in [0.0, 1.0]"
                            )));
                        }
                        if n == 0.0 {
                            0.0
                        } else {
                            n
                        }
                    }
                    Lit::Text(_) => return Err(SqlError::Type(
                        "APPROX_QUANTILE quantile argument must be a numeric literal in [0.0, 1.0]"
                            .into(),
                    )),
                };
                return Ok(Proj::Agg {
                    func: AggFn::ApproxQuantile(canonical_f64_bits(q)),
                    arg: Some(arg),
                    distinct: false,
                });
            }
            if args.len() != 1 {
                return Err(SqlError::Schema(format!(
                    "{fname}() takes exactly one argument in the subset"
                )));
            }
            let distinct = matches!(&f.args, FunctionArguments::List(l) if l.duplicate_treatment == Some(DuplicateTreatment::Distinct));
            let arg = expr_colref(args[0], scope)?;
            if distinct && func != AggFn::Count {
                return unsupported(format!(
                    "{fname}(DISTINCT ...) (only COUNT DISTINCT maps to the Phase-1 kernel)"
                ));
            }
            // APPROX_COUNT_DISTINCT over TEXT counts distinct
            // dictionary codes = distinct strings (the same trick
            // exact COUNT DISTINCT uses), so it is allowed on TEXT;
            // SUM/AVG and statistical aggregates remain numeric-only.
            if func != AggFn::Count
                && func != AggFn::Min
                && func != AggFn::Max
                && func != AggFn::ApproxCountDistinct
                && scope.ty(arg) == ColTy::Text
            {
                return Err(SqlError::Type(format!(
                    "{fname} over a TEXT column (numeric-only)"
                )));
            }
            Ok(Proj::Agg {
                func,
                arg: Some(arg),
                distinct,
            })
        }
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => Ok(Proj::Col(expr_colref(e, scope)?)),
        other => unsupported(format!(
            "expression `{other}` in SELECT (only column refs and supported aggregates)"
        )),
    }
}

/// Aggregates over one selected row-index set (single table) or one
/// gathered joined column. All arithmetic goes through the kernels:
/// `agg_over_indices` for COUNT/SUM/MIN/MAX/AVG, `count_distinct`
/// for COUNT DISTINCT.
fn agg_value(
    func: AggFn,
    distinct: bool,
    values: &[f64],
    text_values: Option<Vec<String>>,
) -> Value {
    if distinct {
        return Value::Num(count_distinct(values) as f64);
    }
    if let Some(texts) = text_values {
        // MIN/MAX over TEXT: SQLite compares the strings (BINARY).
        if texts.is_empty() {
            return Value::Null;
        }
        return match func {
            AggFn::Min => Value::Text(texts.iter().min().unwrap().clone()),
            AggFn::Max => Value::Text(texts.iter().max().unwrap().clone()),
            AggFn::Count => Value::Num(texts.len() as f64),
            _ => unreachable!("SUM/AVG over TEXT rejected at parse"),
        };
    }
    let idx: Vec<u32> = (0..values.len() as u32).collect();
    let set = agg_over_indices(&idx, values);
    aggset_value(func, &set)
}

fn aggset_value(func: AggFn, set: &AggSet) -> Value {
    match func {
        AggFn::Count => Value::Num(set.count as f64),
        AggFn::Sum => set.min.map(|_| Value::Num(set.sum)).unwrap_or(Value::Null),
        AggFn::Min => set.min.map(Value::Num).unwrap_or(Value::Null),
        AggFn::Max => set.max.map(Value::Num).unwrap_or(Value::Null),
        AggFn::Avg => set.avg().map(Value::Num).unwrap_or(Value::Null),
        // An AggSet carries no sketch or central-moment state; those
        // paths are dispatched before any AggSet is consulted.
        // Reaching this arm would fabricate a result from classic
        // aggregates — refuse loudly instead (exactness firewall).
        AggFn::ApproxCountDistinct
        | AggFn::StddevSamp
        | AggFn::StddevPop
        | AggFn::VarSamp
        | AggFn::VarPop
        | AggFn::Skewness
        | AggFn::Kurtosis
        | AggFn::ApproxQuantile(_) => {
            unreachable!("{} bypasses AggSet in agg_for_rows", func.sql_name())
        }
    }
}

// ---------------------------------------------------------------------------
// Statement execution
// ---------------------------------------------------------------------------

impl SqlDb {
    /// Execute exactly one SQL statement.
    pub fn execute(&mut self, sql: &str) -> Result<ExecResult> {
        if let Some(stmt) = self.cached_query_ast(sql) {
            return match stmt.as_ref() {
                Statement::Query(q) => Ok(ExecResult::Rows(self.exec_query(q)?)),
                _ => unreachable!("ast_cache stores Statement::Query only"),
            };
        }
        let stmts = Parser::parse_sql(&SQLiteDialect {}, sql)
            .map_err(|e| SqlError::Parse(e.to_string()))?;
        if stmts.len() != 1 {
            return Err(SqlError::Parse(format!(
                "expected exactly one statement, got {}",
                stmts.len()
            )));
        }
        let stmt = stmts.into_iter().next().expect("checked len == 1");
        if matches!(&stmt, Statement::Query(_)) && sql.len() <= MAX_CACHED_SQL_BYTES {
            let arc = Arc::new(stmt);
            self.insert_cached_query_ast(sql, Arc::clone(&arc));
            return match arc.as_ref() {
                Statement::Query(q) => Ok(ExecResult::Rows(self.exec_query(q)?)),
                _ => unreachable!("matched Statement::Query above"),
            };
        }
        match &stmt {
            Statement::Query(q) => Ok(ExecResult::Rows(self.exec_query(q)?)),
            Statement::Explain {
                describe_alias,
                analyze,
                verbose,
                query_plan,
                estimate,
                statement,
                format,
                options,
            } => Ok(ExecResult::Rows(self.exec_explain(
                describe_alias,
                *analyze,
                *verbose,
                *query_plan,
                *estimate,
                statement,
                format.as_ref(),
                options.as_deref(),
            )?)),
            Statement::CreateTable(ct) => self.exec_create(ct),
            Statement::Insert(ins) => self.exec_insert(ins),
            Statement::Update(u) => {
                self.exec_update(&u.table, &u.assignments, u.selection.as_ref())
            }
            Statement::Delete(d) => self.exec_delete(d),
            other => unsupported(format!(
                "statement {} (only SELECT/CREATE TABLE/INSERT/UPDATE/DELETE are in the subset; EXPLAIN supports SELECT only)",
                stmt_kind(other)
            )),
        }
    }

    fn next_ast_tick(&mut self) -> u64 {
        self.ast_clock = self.ast_clock.wrapping_add(1);
        self.ast_clock
    }

    fn cached_query_ast(&mut self, sql: &str) -> Option<Arc<Statement>> {
        if !self.ast_cache.contains_key(sql) {
            return None;
        }
        let tick = self.next_ast_tick();
        let entry = self.ast_cache.get_mut(sql)?;
        entry.1 = tick;
        Some(Arc::clone(&entry.0))
    }

    fn insert_cached_query_ast(&mut self, sql: &str, stmt: Arc<Statement>) {
        if self.ast_cache.len() >= MAX_AST_CACHE && !self.ast_cache.contains_key(sql) {
            if let Some(evict_key) = self
                .ast_cache
                .iter()
                .min_by_key(|(_, (_, tick))| *tick)
                .map(|(k, _)| k.clone())
            {
                self.ast_cache.remove(&evict_key);
            }
        }
        let tick = self.next_ast_tick();
        self.ast_cache.insert(sql.to_string(), (stmt, tick));
    }

    /// Execute several `;`-separated statements (test/CLI helper).
    pub fn execute_script(&mut self, sql: &str) -> Result<Vec<ExecResult>> {
        let stmts = Parser::parse_sql(&SQLiteDialect {}, sql)
            .map_err(|e| SqlError::Parse(e.to_string()))?;
        let mut out = Vec::new();
        for s in &stmts {
            out.push(match s {
                Statement::Query(q) => ExecResult::Rows(self.exec_query(q)?),
                Statement::Explain {
                    describe_alias,
                    analyze,
                    verbose,
                    query_plan,
                    estimate,
                    statement,
                    format,
                    options,
                } => ExecResult::Rows(self.exec_explain(
                    describe_alias,
                    *analyze,
                    *verbose,
                    *query_plan,
                    *estimate,
                    statement,
                    format.as_ref(),
                    options.as_deref(),
                )?),
                Statement::CreateTable(ct) => self.exec_create(ct)?,
                Statement::Insert(ins) => self.exec_insert(ins)?,
                Statement::Update(u) => {
                    self.exec_update(&u.table, &u.assignments, u.selection.as_ref())?
                }
                Statement::Delete(d) => self.exec_delete(d)?,
                other => return unsupported(format!("statement {} (only SELECT/CREATE TABLE/INSERT/UPDATE/DELETE are in the subset; EXPLAIN supports SELECT only)", stmt_kind(other))),
            });
        }
        Ok(out)
    }

    // -- CREATE TABLE -------------------------------------------------
    fn exec_create(&mut self, ct: &CreateTable) -> Result<ExecResult> {
        if ct.or_replace {
            return unsupported("CREATE OR REPLACE TABLE");
        }
        if !ct.constraints.is_empty() {
            return unsupported("table constraints in CREATE TABLE (PRIMARY KEY/FOREIGN KEY/CHECK are not enforced by the L3 store)");
        }
        let name = object_name_string(&ct.name)?;
        if name.is_empty() {
            return Err(SqlError::Schema("empty table name".into()));
        }
        if self.table(&name).is_some() {
            if ct.if_not_exists {
                return Ok(ExecResult::Ok);
            }
            return Err(SqlError::Schema(format!("table {name} already exists")));
        }
        let mut seen = HashSet::with_capacity(ct.columns.len());
        let mut cols = Vec::new();
        for c in &ct.columns {
            if c.name.value.is_empty() {
                return Err(SqlError::Schema("empty column name".into()));
            }
            if !seen.insert(c.name.value.to_ascii_lowercase()) {
                return Err(SqlError::Schema(format!(
                    "duplicate column {}",
                    c.name.value
                )));
            }
            if !c.options.is_empty() {
                return unsupported(format!(
                    "column constraint on {} (constraints are not enforced by the L3 store)",
                    c.name.value
                ));
            }
            let ty = match &c.data_type {
                DataType::Int(_)
                | DataType::Integer(_)
                | DataType::BigInt(_)
                | DataType::SmallInt(_)
                | DataType::TinyInt(_)
                | DataType::Float(_)
                | DataType::Real
                | DataType::Double(_)
                | DataType::DoublePrecision
                | DataType::Numeric(_)
                | DataType::Decimal(_) => ColTy::Num,
                DataType::Text | DataType::Varchar(_) | DataType::Char(_) | DataType::String(_) => {
                    ColTy::Text
                }
                other => {
                    return unsupported(format!(
                        "column type {other} (only numeric and TEXT types)"
                    ))
                }
            };
            cols.push((c.name.value.clone(), ty));
        }
        if cols.is_empty() {
            return Err(SqlError::Schema("CREATE TABLE with no columns".into()));
        }
        let data = cols
            .iter()
            .map(|(_, ty)| match ty {
                ColTy::Num => ColData::Num(Vec::new()),
                ColTy::Text => ColData::Txt(TextColumn::from_strs(&[])),
            })
            .collect();
        self.tables.push(Table { name, cols, data });
        Ok(ExecResult::Ok)
    }

    // -- INSERT ---------------------------------------------------------
    fn exec_insert(&mut self, ins: &Insert) -> Result<ExecResult> {
        if ins.or.is_some() {
            return unsupported("INSERT OR <conflict clause>");
        }
        if ins.on.is_some() {
            return unsupported("INSERT ... ON CONFLICT");
        }
        if ins.returning.is_some() {
            return unsupported("INSERT ... RETURNING");
        }
        let name = match &ins.table {
            TableObject::TableName(n) => object_name_string(n)?,
            other => return unsupported(format!("INSERT INTO {other}")),
        };
        let src = ins
            .source
            .as_ref()
            .ok_or_else(|| SqlError::Schema("INSERT without VALUES".into()))?;
        let rows_expr: &Vec<Parens<Vec<Expr>>> = match &*src.body {
            SetExpr::Values(v) => &v.rows,
            SetExpr::Select(_) => {
                return unsupported("INSERT INTO ... SELECT (only VALUES rows load data)")
            }
            other => return unsupported(format!("INSERT source {other}")),
        };
        if src.with.is_some() {
            return unsupported("WITH/CTE in INSERT");
        }
        let table = self
            .table_mut(&name)
            .ok_or_else(|| SqlError::Schema(format!("no such table: {name}")))?;
        // Target column order.
        let target: Vec<usize> = if ins.columns.is_empty() {
            (0..table.cols.len()).collect()
        } else {
            let mut v = Vec::new();
            for id in &ins.columns {
                let cname = object_name_string(id)?;
                v.push(
                    table
                        .col_index(&cname)
                        .ok_or_else(|| SqlError::Schema(format!("no such column: {cname}")))?,
                );
            }
            v
        };
        if target.len() != table.cols.len() {
            return unsupported("partial-column INSERT (every column needs a value: L3 columns have no defaults/NULLs)");
        }
        // Stage literal values before touching any column or interning text.
        // A failed statement must leave every column at its original length.
        let mut covered = vec![false; target.len()];
        for &ci in &target {
            if std::mem::replace(&mut covered[ci], true) {
                return Err(SqlError::Schema(format!(
                    "duplicate INSERT column {}",
                    table.cols[ci].0
                )));
            }
        }
        let mut pending = Vec::new();
        for row in rows_expr {
            if row.len() != target.len() {
                return Err(SqlError::Schema(format!(
                    "INSERT row has {} values for {} columns",
                    row.len(),
                    target.len()
                )));
            }
            for (&ci, e) in target.iter().zip(&row.content) {
                let lit = literal(e)?;
                match (&table.data[ci], &lit) {
                    (ColData::Num(_), Lit::Num(_)) | (ColData::Txt(_), Lit::Text(_)) => {
                        pending.push(lit)
                    }
                    (ColData::Num(_), _) => {
                        return Err(SqlError::Type(format!(
                            "string value for numeric column {}",
                            table.cols[ci].0
                        )))
                    }
                    (ColData::Txt(_), _) => {
                        return Err(SqlError::Type(format!(
                            "numeric value for TEXT column {}",
                            table.cols[ci].0
                        )))
                    }
                }
            }
        }
        for (&ci, lit) in target.iter().cycle().zip(pending) {
            match (&mut table.data[ci], lit) {
                (ColData::Num(v), Lit::Num(n)) => v.push(n),
                (ColData::Txt(t), Lit::Text(s)) => t.codes.push(t.dict.intern(&s) as f64),
                _ => unreachable!("validated INSERT literals"),
            }
        }
        Ok(ExecResult::Affected(rows_expr.len()))
    }

    // -- UPDATE / DELETE (Phase-4 snapshot-rebuild model) ---------------
    fn single_table_scope(&self, name: &str) -> Result<Scope<'_>> {
        let t = self
            .table(name)
            .ok_or_else(|| SqlError::Schema(format!("no such table: {name}")))?;
        Ok(Scope {
            tables: vec![(t.name.clone(), t)],
        })
    }

    fn exec_update(
        &mut self,
        table: &TableWithJoins,
        assignments: &[Assignment],
        selection: Option<&Expr>,
    ) -> Result<ExecResult> {
        let (name, _) = table_factor_name(&table.relation)?;
        if !table.joins.is_empty() {
            return unsupported("UPDATE with JOIN");
        }
        let scope = self.single_table_scope(&name)?;
        let conjs = match selection {
            Some(e) => parse_where(e, &scope)?,
            None => Vec::new(),
        };
        let mut sets: Vec<(usize, Lit)> = Vec::new();
        for a in assignments {
            let colname = match &a.target {
                AssignmentTarget::ColumnName(n) => object_name_string(n)?,
                other => return unsupported(format!("UPDATE target {other}")),
            };
            let t = scope.tables[0].1;
            let ci = t
                .col_index(&colname)
                .ok_or_else(|| SqlError::Schema(format!("no such column: {colname}")))?;
            let lit = literal(&a.value)?;
            check_lit_ty(&scope, ColRef { table: 0, col: ci }, &lit)?;
            sets.push((ci, lit));
        }
        let t = self.table_mut(&name).expect("scope resolved");
        let mut affected = 0usize;
        for row in 0..t.rows() {
            if conjs
                .iter()
                .all(|c| c.matches(&scope_for_table(t), (row, row)))
            {
                affected += 1;
                for (ci, lit) in &sets {
                    match (&mut t.data[*ci], lit) {
                        (ColData::Num(v), Lit::Num(n)) => v[row] = *n,
                        (ColData::Txt(tc), Lit::Text(s)) => {
                            let code = tc.dict.intern(s);
                            tc.codes[row] = code as f64;
                        }
                        _ => unreachable!("type-checked"),
                    }
                }
            }
        }
        Ok(ExecResult::Affected(affected))
    }

    fn exec_delete(&mut self, d: &Delete) -> Result<ExecResult> {
        if d.tables.len() > 1 || d.using.is_some() {
            return unsupported("multi-table DELETE / DELETE ... USING");
        }
        let from_vec = match &d.from {
            FromTable::WithFromKeyword(v) | FromTable::WithoutKeyword(v) => v,
        };
        let from = from_vec
            .first()
            .ok_or_else(|| SqlError::Schema("DELETE without FROM".into()))?;
        if !from.joins.is_empty() {
            return unsupported("DELETE with JOIN");
        }
        let (name, _) = table_factor_name(&from.relation)?;
        let scope = self.single_table_scope(&name)?;
        let conjs = match &d.selection {
            Some(e) => parse_where(e, &scope)?,
            None => Vec::new(),
        };
        let t = self.table_mut(&name).expect("scope resolved");
        let keep: Vec<usize> = {
            let sc = scope_for_table(t);
            (0..t.rows())
                .filter(|&r| !conjs.iter().all(|c| c.matches(&sc, (r, r))))
                .collect()
        };
        let before = t.rows();
        for col in t.data.iter_mut() {
            match col {
                ColData::Num(v) => *v = keep.iter().map(|&i| v[i]).collect(),
                ColData::Txt(tc) => {
                    tc.codes = keep.iter().map(|&i| tc.codes[i]).collect();
                }
            }
        }
        Ok(ExecResult::Affected(before - keep.len()))
    }
}

fn scope_for_table(t: &Table) -> Scope<'_> {
    Scope {
        tables: vec![(t.name.clone(), t)],
    }
}

fn stmt_kind(s: &Statement) -> String {
    let d = format!("{s}");
    d.split_whitespace().take(2).collect::<Vec<_>>().join(" ")
}

fn object_name_string(n: &ObjectName) -> Result<String> {
    let parts: Vec<String> = n.0.iter().map(part_string).collect();
    if parts.len() == 1 {
        Ok(parts[0].clone())
    } else {
        unsupported(format!("qualified object name {n}"))
    }
}

/// (table name, alias) from a FROM table factor; anything that is not
/// a plain table reference is UNSUPPORTED (subqueries, table fns).
fn table_factor_name(tf: &TableFactor) -> Result<(String, Option<String>)> {
    match tf {
        TableFactor::Table {
            name, alias, args, ..
        } => {
            if args.is_some() {
                return unsupported("table function in FROM");
            }
            if let Some(a) = alias {
                if !a.columns.is_empty() {
                    return unsupported("table alias column list in FROM");
                }
            }
            Ok((
                object_name_string(name)?,
                alias.as_ref().map(|a| a.name.value.clone()),
            ))
        }
        TableFactor::Derived { .. } => unsupported("subquery in FROM (derived table)"),
        other => unsupported(format!("FROM item {other}")),
    }
}

// ---------------------------------------------------------------------------
// SELECT execution
// ---------------------------------------------------------------------------

/// Canonical group/distinct key for a value (`-0.0 == 0.0`, all `NaN`s collapsed).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    Num(u64),
    Text(String),
}

fn key_of(v: &Value) -> Key {
    match v {
        Value::Num(n) => Key::Num(canonical_f64_bits(*n)),
        Value::Text(s) => Key::Text(s.clone()),
        Value::Null => Key::Num(0), // never a stored key; placeholder
    }
}

struct OrderTerm {
    alias: Option<String>,
    ordinal: Option<usize>,
    col: Option<ColRef>,
    desc: bool,
}

struct BoundQuery<'a> {
    scope: Scope<'a>,
    join_on: Option<(ColRef, ColRef)>,
    conjs: Vec<Conj>,
    group_cols: Vec<ColRef>,
    proj: Vec<ProjItem>,
    has_agg: bool,
    distinct: bool,
    order_terms: Vec<OrderTerm>,
    limit: Option<usize>,
    offset: usize,
}

impl<'a> BoundQuery<'a> {
    fn uses_fast_filter_agg_multi(&self) -> bool {
        self.scope.tables.len() == 1
            && self.group_cols.is_empty()
            && self.has_agg
            && !self.conjs.is_empty()
            && self.conjs.iter().all(|c| {
                matches!(
                    c,
                    Conj::Cmp {
                        lit: Lit::Num(_),
                        ..
                    } | Conj::Between {
                        lo: Lit::Num(_),
                        hi: Lit::Num(_),
                        ..
                    }
                )
            })
            && self.proj.iter().any(|p| {
                matches!(
                    p.proj,
                    Proj::Agg {
                        func,
                        arg: Some(a),
                        distinct: false,
                    } if func.is_classic() && self.scope.ty(a) == ColTy::Num
                )
            })
    }

    fn uses_fast_filter_agg_in(&self) -> bool {
        self.scope.tables.len() == 1
            && self.group_cols.is_empty()
            && self.has_agg
            && self.conjs.len() == 1
            && matches!(
                &self.conjs[0],
                Conj::In { col, lits }
                    if self.scope.ty(*col) == ColTy::Text
                        && lits.iter().all(|l| matches!(l, Lit::Text(_)))
            )
            && self.proj.iter().any(|p| {
                matches!(
                    p.proj,
                    Proj::Agg {
                        func,
                        arg: Some(a),
                        distinct: false,
                    } if func.is_classic() && self.scope.ty(a) == ColTy::Num
                )
            })
    }

    fn has_non_aggset_agg(&self) -> bool {
        self.proj.iter().any(|p| match p.proj {
            Proj::Agg {
                func,
                arg,
                distinct,
            } => {
                if arg.is_none() {
                    return true;
                }
                distinct
                    || !func.is_classic()
                    || arg.is_some_and(|a| self.scope.ty(a) == ColTy::Text)
            }
            _ => false,
        })
    }
}

fn col_label(scope: &Scope, c: ColRef) -> String {
    format!(
        "{}.{}",
        scope.tables[c.table].0, scope.tables[c.table].1.cols[c.col].0
    )
}

fn cmp_op_str(op: CmpOp) -> &'static str {
    match op {
        CmpOp::Eq => "=",
        CmpOp::Ne => "!=",
        CmpOp::Lt => "<",
        CmpOp::Le => "<=",
        CmpOp::Gt => ">",
        CmpOp::Ge => ">=",
    }
}

fn fmt_lit(lit: &Lit) -> String {
    match lit {
        Lit::Num(n) => {
            if *n == 0.0 {
                "0".to_string()
            } else {
                format!("{n}")
            }
        }
        Lit::Text(s) => format!("'{}'", s.replace('\'', "''")),
    }
}

fn fmt_conj(scope: &Scope, c: &Conj) -> String {
    match c {
        Conj::Cmp { col, op, lit } => {
            format!(
                "{} {} {}",
                col_label(scope, *col),
                cmp_op_str(*op),
                fmt_lit(lit)
            )
        }
        Conj::In { col, lits } => {
            format!("{} IN ({} literal(s))", col_label(scope, *col), lits.len())
        }
        Conj::Between { col, lo, hi } => format!(
            "{} BETWEEN {} AND {}",
            col_label(scope, *col),
            fmt_lit(lo),
            fmt_lit(hi)
        ),
    }
}

fn fmt_proj_item(scope: &Scope, p: &ProjItem) -> String {
    let base = match &p.proj {
        Proj::Star => "*".to_string(),
        Proj::Col(c) => col_label(scope, *c),
        Proj::Agg {
            func,
            arg,
            distinct,
        } => match (func, arg) {
            (AggFn::Count, None) => "COUNT(*)".to_string(),
            (AggFn::ApproxQuantile(bits), Some(a)) => {
                format!(
                    "APPROX_QUANTILE({}, {})",
                    col_label(scope, *a),
                    f64::from_bits(*bits)
                )
            }
            (f, Some(a)) if *distinct => {
                format!("{}(DISTINCT {})", f.sql_name(), col_label(scope, *a))
            }
            (f, Some(a)) => format!("{}({})", f.sql_name(), col_label(scope, *a)),
            (f, None) => format!("{}(*)", f.sql_name()),
        },
    };
    match &p.alias {
        Some(a) => format!("{base} AS {a}"),
        None => base,
    }
}

impl SqlDb {
    fn bind_query<'a>(&'a self, q: &Query) -> Result<BoundQuery<'a>> {
        if q.with.is_some() {
            return unsupported("WITH / CTE (subqueries are outside the L3 subset)");
        }
        if q.fetch.is_some() || !q.locks.is_empty() {
            return unsupported("FETCH / FOR UPDATE locking clause");
        }
        if q.for_clause.is_some() || q.settings.is_some() || q.format_clause.is_some() {
            return unsupported("query suffix clause (FOR / SETTINGS / FORMAT)");
        }
        if !q.pipe_operators.is_empty() {
            return unsupported("pipe operators");
        }
        let sel: &Select = match &*q.body {
            SetExpr::Select(s) => s,
            SetExpr::Values(_) => return unsupported("bare VALUES as a query"),
            other => return unsupported(format!("set operation / compound query `{other}` (UNION/INTERSECT/EXCEPT are outside the subset)")),
        };
        if sel.having.is_some() {
            return unsupported("HAVING (outside the L3 subset)");
        }
        if !sel.named_window.is_empty() {
            return unsupported("WINDOW clause (window functions are deferred post-L3)");
        }
        if sel.top.is_some()
            || sel.top_before_distinct
            || sel.into.is_some()
            || sel.prewhere.is_some()
            || sel.exclude.is_some()
            || !sel.lateral_views.is_empty()
            || !sel.cluster_by.is_empty()
            || !sel.distribute_by.is_empty()
            || !sel.sort_by.is_empty()
            || sel.qualify.is_some()
            || sel.value_table_mode.is_some()
            || !sel.connect_by.is_empty()
        {
            return unsupported("unsupported SELECT clause extension");
        }
        let distinct = match &sel.distinct {
            // `ALL` is the SQL default (keep duplicates), same as omitted.
            None | Some(Distinct::All) => false,
            Some(Distinct::Distinct) => true,
            Some(Distinct::On(_)) => return unsupported("SELECT DISTINCT ON"),
        };

        // ---- FROM: one table, optionally one inner equi-join ----
        if sel.from.len() != 1 {
            return unsupported("SELECT without FROM, or comma joins (exactly one FROM item, with at most one JOIN)");
        }
        let twj = &sel.from[0];
        let (base_name, base_alias) = table_factor_name(&twj.relation)?;
        let base = self
            .table(&base_name)
            .ok_or_else(|| SqlError::Schema(format!("no such table: {base_name}")))?;
        let mut scope_tables: Vec<(String, &'a Table)> =
            vec![(base_alias.unwrap_or_else(|| base.name.clone()), base)];
        let mut join_on: Option<(ColRef, ColRef)> = None;
        if twj.joins.len() > 1 {
            return unsupported(
                "multi-way JOIN (only one two-table inner equi-join is in the subset)",
            );
        }
        if let Some(j) = twj.joins.first() {
            if j.global {
                return unsupported("GLOBAL JOIN");
            }
            let (jname, jalias) = table_factor_name(&j.relation)?;
            let jt = self
                .table(&jname)
                .ok_or_else(|| SqlError::Schema(format!("no such table: {jname}")))?;
            scope_tables.push((jalias.unwrap_or_else(|| jt.name.clone()), jt));
            let constraint = match &j.join_operator {
                JoinOperator::Join(c) | JoinOperator::Inner(c) => c,
                JoinOperator::Left(_) | JoinOperator::LeftOuter(_) => {
                    return unsupported(
                        "LEFT [OUTER] JOIN (only inner equi-join is in the L2/L3 subset)",
                    );
                }
                JoinOperator::Right(_)
                | JoinOperator::RightOuter(_)
                | JoinOperator::FullOuter(_) => {
                    return unsupported(
                        "RIGHT/FULL OUTER JOIN (only inner equi-join is in the subset)",
                    );
                }
                JoinOperator::CrossJoin(_) | JoinOperator::CrossApply => {
                    return unsupported("CROSS JOIN (only inner equi-join is in the subset)");
                }
                other => return unsupported(format!("join type {other:?}")),
            };
            let on_expr = match constraint {
                JoinConstraint::On(e) => e,
                JoinConstraint::Using(_) | JoinConstraint::UsingAlias(..) => {
                    return unsupported("JOIN ... USING (use ON a.x = b.y)")
                }
                JoinConstraint::Natural => return unsupported("NATURAL JOIN"),
                JoinConstraint::None => return unsupported("JOIN without ON"),
            };
            let scope = Scope {
                tables: scope_tables.clone(),
            };
            let (lc, rc) = parse_join_on(on_expr, &scope)?;
            // Normalise: lc on table 0, rc on table 1.
            let (lc, rc) = if lc.table == 0 { (lc, rc) } else { (rc, lc) };
            // Validate compatible join key types at bind time for both EXPLAIN and execution.
            match (scope.ty(lc), scope.ty(rc)) {
                (ColTy::Num, ColTy::Num) | (ColTy::Text, ColTy::Text) => {}
                _ => {
                    return Err(SqlError::Type(
                        "JOIN ON between a numeric and a TEXT column".into(),
                    ))
                }
            }
            join_on = Some((lc, rc));
        }
        let scope = Scope {
            tables: scope_tables,
        };

        // ---- WHERE ----
        let conjs: Vec<Conj> = match &sel.selection {
            Some(e) => parse_where(e, &scope)?,
            None => Vec::new(),
        };

        // ---- GROUP BY keys ----
        let group_cols: Vec<ColRef> = match &sel.group_by {
            GroupByExpr::Expressions(exprs, mods) => {
                if !mods.is_empty() {
                    return unsupported("GROUP BY modifiers (ROLLUP/CUBE/GROUPING SETS)");
                }
                let mut v = Vec::new();
                for e in exprs {
                    v.push(expr_colref(e, &scope)?);
                }
                v
            }
            GroupByExpr::All(_) => return unsupported("GROUP BY ALL"),
        };

        // ---- Projection ----
        let proj = parse_projection(&sel.projection, &scope)?;
        let has_agg = proj.iter().any(|p| matches!(p.proj, Proj::Agg { .. }));
        let has_star = proj.iter().any(|p| matches!(p.proj, Proj::Star));
        if has_star && (has_agg || !group_cols.is_empty() || scope.tables.len() > 1) {
            return unsupported(
                "SELECT * with aggregates, GROUP BY or JOIN (expand the columns explicitly)",
            );
        }
        if !group_cols.is_empty() {
            for p in &proj {
                if let Proj::Col(c) = p.proj {
                    if !group_cols.contains(&c) {
                        return unsupported(
                            "column in SELECT that is neither a GROUP BY key nor an aggregate",
                        );
                    }
                }
            }
        } else if has_agg {
            for p in &proj {
                if matches!(p.proj, Proj::Col(_)) {
                    return unsupported("bare column with aggregates and no GROUP BY (SQLite would pick an arbitrary row; the subset refuses)");
                }
            }
        }

        // ORDER BY terms (resolved against aliases / colrefs).
        let order_terms = parse_order_by(q, &scope, &proj)?;
        if !group_cols.is_empty() || has_agg {
            // Validate non-grouped/non-projected ORDER BY column terms at bind time.
            for t in &order_terms {
                if t.ordinal.is_some() || t.alias.is_some() {
                    continue;
                }
                if let Some(c) = t.col {
                    let pos = proj
                        .iter()
                        .position(|p| matches!(p.proj, Proj::Col(pc) if pc == c));
                    if pos.is_none() {
                        if group_cols.contains(&c) {
                            return unsupported("ORDER BY a GROUP BY key that is not projected (project it or alias the aggregate)");
                        }
                        return unsupported(
                            "ORDER BY a non-grouped column in an aggregate/GROUP BY query",
                        );
                    }
                }
            }
        }

        // LIMIT / OFFSET
        let (limit, offset) = parse_limit(q)?;

        Ok(BoundQuery {
            scope,
            join_on,
            conjs,
            group_cols,
            proj,
            has_agg,
            distinct,
            order_terms,
            limit,
            offset,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn exec_explain(
        &self,
        describe_alias: &DescribeAlias,
        analyze: bool,
        verbose: bool,
        _query_plan: bool,
        estimate: bool,
        statement: &Statement,
        format: Option<&AnalyzeFormatKind>,
        options: Option<&[UtilityOption]>,
    ) -> Result<Vec<Vec<Value>>> {
        if *describe_alias != DescribeAlias::Explain {
            return unsupported("DESC / DESCRIBE (use EXPLAIN <SELECT ...>)");
        }
        if analyze {
            return unsupported("EXPLAIN ANALYZE (use EXPLAIN <SELECT ...>)");
        }
        if verbose {
            return unsupported("EXPLAIN VERBOSE (use EXPLAIN <SELECT ...>)");
        }
        if estimate {
            return unsupported("EXPLAIN ESTIMATE (use EXPLAIN <SELECT ...>)");
        }
        if format.is_some() {
            return unsupported(
                "EXPLAIN FORMAT (only default deterministic plan rows are supported)",
            );
        }
        if options.is_some() {
            return unsupported("EXPLAIN options (use EXPLAIN <SELECT ...>)");
        }
        let q = match statement {
            Statement::Query(q) => q,
            _ => return unsupported("EXPLAIN only supports SELECT queries in the L3 subset"),
        };
        let plan = self.bind_query(q)?;
        let mut rows: Vec<Vec<Value>> = Vec::new();
        let mut push_step = |step: &str, detail: String| {
            rows.push(vec![Value::Text(step.to_string()), Value::Text(detail)]);
        };

        // 1. SCAN
        if plan.scope.tables.len() == 1 {
            let (qual, t) = &plan.scope.tables[0];
            push_step(
                "SCAN",
                format!(
                    "table={} alias={} rows={} cols={}",
                    t.name,
                    qual,
                    t.rows(),
                    t.cols.len()
                ),
            );
        } else {
            let (lq, lt) = &plan.scope.tables[0];
            let (rq, rt) = &plan.scope.tables[1];
            push_step(
                "SCAN",
                format!(
                    "left={} alias={} rows={}, right={} alias={} rows={}",
                    lt.name,
                    lq,
                    lt.rows(),
                    rt.name,
                    rq,
                    rt.rows()
                ),
            );
        }

        // 2. JOIN
        if let Some((lc, rc)) = plan.join_on {
            let key_ty = match plan.scope.ty(lc) {
                ColTy::Num => "NUM",
                ColTy::Text => "TEXT-dict-remap",
            };
            push_step(
                "JOIN",
                format!(
                    "inner hash_join_pairs on {} = {} (key_type={key_ty})",
                    col_label(&plan.scope, lc),
                    col_label(&plan.scope, rc)
                ),
            );
        }

        // 3. FILTER
        let fast_multi = plan.uses_fast_filter_agg_multi();
        let fast_in = !fast_multi && plan.uses_fast_filter_agg_in();
        if !plan.conjs.is_empty() {
            let pushdown = if fast_multi {
                if plan.has_non_aggset_agg() {
                    "filter_agg_multi+row_filter"
                } else {
                    "filter_agg_multi"
                }
            } else if fast_in {
                if plan.has_non_aggset_agg() {
                    "filter_agg_in+row_filter"
                } else {
                    "filter_agg_in"
                }
            } else {
                "none (row_filter)"
            };
            let preds = plan
                .conjs
                .iter()
                .map(|c| fmt_conj(&plan.scope, c))
                .collect::<Vec<_>>()
                .join(" AND ");
            push_step(
                "FILTER",
                format!(
                    "conjuncts={} pushdown={pushdown} predicates=[{preds}]",
                    plan.conjs.len()
                ),
            );
        }

        // 4. GROUP_BY
        if !plan.group_cols.is_empty() {
            let keys = plan
                .group_cols
                .iter()
                .map(|&c| col_label(&plan.scope, c))
                .collect::<Vec<_>>()
                .join(", ");
            push_step("GROUP_BY", format!("hash keys=[{keys}]"));
        }

        // 5. AGGREGATE
        if plan.has_agg {
            let mode = if plan.group_cols.is_empty() {
                "global"
            } else {
                "grouped"
            };
            let direct_slice =
                plan.scope.tables.len() == 1 && plan.conjs.is_empty() && plan.group_cols.is_empty();
            let kernels = plan
                .proj
                .iter()
                .filter_map(|p| match p.proj {
                    Proj::Agg {
                        func,
                        arg,
                        distinct,
                    } => {
                        let desc = match (func, arg) {
                            (AggFn::Count, None) => "COUNT(*)->row_count".to_string(),
                            (AggFn::ApproxCountDistinct, Some(a)) => {
                                format!("APPROX_COUNT_DISTINCT({})->hll", col_label(&plan.scope, a))
                            }
                            (AggFn::ApproxQuantile(bits), Some(a)) => {
                                let src = if direct_slice {
                                    "direct_slice"
                                } else {
                                    "gathered"
                                };
                                format!(
                                    "APPROX_QUANTILE({}, {})->rulite_zonemap::TDigest(c={DEFAULT_TDIGEST_COMPRESSION},{src})",
                                    col_label(&plan.scope, a),
                                    f64::from_bits(bits)
                                )
                            }
                            (f, Some(a)) if f.is_stats() => {
                                let src = if direct_slice {
                                    "direct_slice"
                                } else {
                                    "gathered"
                                };
                                format!(
                                    "{}({})->rulite_stats::Moments(sterbenz,{src})",
                                    f.sql_name(),
                                    col_label(&plan.scope, a)
                                )
                            }
                            (AggFn::Count, Some(a)) if distinct => {
                                format!("COUNT(DISTINCT {})->count_distinct(exact)", col_label(&plan.scope, a))
                            }
                            (f, Some(a)) => {
                                let k = if plan.scope.ty(a) == ColTy::Text {
                                    match f {
                                        AggFn::Count => "row_count",
                                        _ => "text_scan",
                                    }
                                } else if fast_multi {
                                    "filter_agg_multi"
                                } else if fast_in {
                                    "filter_agg_in"
                                } else {
                                    "agg_over_indices"
                                };
                                format!("{}({})->{k}", f.sql_name(), col_label(&plan.scope, a))
                            }
                            (f, None) => format!("{}(*)->row_count", f.sql_name()),
                        };
                        Some(desc)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(", ");
            push_step("AGGREGATE", format!("mode={mode} kernels=[{kernels}]"));
        }

        // 6. PROJECTION
        let items = plan
            .proj
            .iter()
            .map(|p| fmt_proj_item(&plan.scope, p))
            .collect::<Vec<_>>()
            .join(", ");
        push_step("PROJECTION", format!("items={} [{items}]", plan.proj.len()));

        // 7. DISTINCT
        if plan.distinct {
            push_step("DISTINCT", "hash_dedup canonical_key".to_string());
        }

        // 8. ORDER_BY
        if !plan.order_terms.is_empty() {
            let terms = plan
                .order_terms
                .iter()
                .map(|t| {
                    let dir = if t.desc { "DESC" } else { "ASC" };
                    if let Some(o) = t.ordinal {
                        format!("#{} {dir}", o + 1)
                    } else if let Some(a) = &t.alias {
                        format!("{a} {dir}")
                    } else if let Some(c) = t.col {
                        format!("{} {dir}", col_label(&plan.scope, c))
                    } else {
                        dir.to_string()
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            push_step("ORDER_BY", format!("sort [{terms}]"));
        }

        // 9. LIMIT
        if plan.limit.is_some() || plan.offset > 0 {
            let lim = plan
                .limit
                .map(|n| n.to_string())
                .unwrap_or_else(|| "ALL".to_string());
            push_step("LIMIT", format!("limit={lim} offset={}", plan.offset));
        }

        Ok(rows)
    }

    fn exec_query(&self, q: &Query) -> Result<Vec<Vec<Value>>> {
        let bound = self.bind_query(q)?;
        let scope = &bound.scope;
        let conjs = &bound.conjs;
        let group_cols = &bound.group_cols;
        let proj = &bound.proj;
        let order_terms = &bound.order_terms;

        // ---- Execute in one of three modes ----
        // Avoid materializing a full `(0..n)` row-index Vec when a single-table
        // unfiltered global aggregate only uses direct-slice/row-count kernels.
        let direct_global = bound.join_on.is_none()
            && conjs.is_empty()
            && group_cols.is_empty()
            && bound.has_agg
            && proj.iter().all(|p| match p.proj {
                Proj::Agg {
                    func,
                    arg,
                    distinct: false,
                } => {
                    arg.is_none()
                        || func.is_stats()
                        || matches!(func, AggFn::ApproxQuantile(_) | AggFn::ApproxCountDistinct)
                }
                _ => false,
            });
        let mut rows: Vec<Vec<Value>> = if direct_global {
            let row_count = scope.tables[0].1.rows();
            vec![self.exec_aggregate_row(scope, row_count, &[], conjs, proj)?]
        } else {
            let left_rows = scope.tables[0].1.rows();
            let joined: Vec<(usize, usize)> = match bound.join_on {
                None => (0..left_rows).map(|i| (i, i)).collect(),
                Some((lc, rc)) => {
                    let pairs = join_pairs(scope, lc, rc)?;
                    pairs
                        .left
                        .iter()
                        .zip(pairs.right.iter())
                        .map(|(&l, &r)| (l as usize, r as usize))
                        .collect()
                }
            };

            // ---- WHERE ----
            let selected: Vec<(usize, usize)> = if conjs.is_empty() {
                joined
            } else {
                joined
                    .into_iter()
                    .filter(|&lr| conjs.iter().all(|c| c.matches(scope, lr)))
                    .collect()
            };

            if !group_cols.is_empty() {
                self.exec_grouped(scope, &selected, group_cols, proj, order_terms)?
            } else if bound.has_agg {
                let row_count = selected.len();
                vec![self.exec_aggregate_row(scope, row_count, &selected, conjs, proj)?]
            } else {
                self.exec_row_output(scope, &selected, proj, order_terms)?
            }
        };

        if bound.distinct {
            let mut seen: HashSet<Vec<Key>> = HashSet::new();
            rows.retain(|r| seen.insert(r.iter().map(key_of).collect()));
        }

        // ORDER BY for grouped/aggregate modes sorts the output rows;
        // row-output mode already sorted its source rows above (and
        // re-sorts here only when every term is an output alias /
        // ordinal, handled inside exec_row_output).
        if !group_cols.is_empty() || bound.has_agg {
            sort_output_rows(&mut rows, order_terms, proj, group_cols, scope)?;
        }

        // LIMIT/OFFSET over the final output.
        let rows: Vec<Vec<Value>> = rows
            .into_iter()
            .skip(bound.offset)
            .take(bound.limit.unwrap_or(usize::MAX))
            .collect();
        Ok(rows)
    }

    /// Aggregate-without-GROUP-BY: exactly one output row.
    fn exec_aggregate_row(
        &self,
        scope: &Scope,
        row_count: usize,
        selected: &[(usize, usize)],
        conjs: &[Conj],
        proj: &[ProjItem],
    ) -> Result<Vec<Value>> {
        // Fast path (single table, all-numeric conjuncts): the
        // Phase-1 filter_agg_multi kernel computes the whole AggSet
        // per classic numeric aggregate argument column in one pass.
        let fast = scope.tables.len() == 1
            && conjs.iter().all(|c| {
                matches!(
                    c,
                    Conj::Cmp {
                        lit: Lit::Num(_),
                        ..
                    } | Conj::Between {
                        lo: Lit::Num(_),
                        hi: Lit::Num(_),
                        ..
                    }
                )
            });
        let mut aggsets: HashMap<usize, AggSet> = HashMap::new();
        if fast {
            let t = scope.tables[0].1;
            for p in proj {
                if let Proj::Agg {
                    func,
                    arg: Some(a),
                    distinct: false,
                } = p.proj
                {
                    if func.is_classic() && scope.ty(a) == ColTy::Num {
                        aggsets.entry(a.col).or_insert_with(|| {
                            let mut specs: Vec<PredSpec> = Vec::new();
                            for c in conjs {
                                match c {
                                    Conj::Cmp {
                                        col,
                                        op,
                                        lit: Lit::Num(thr),
                                    } => specs.push(PredSpec {
                                        col: t.data[col.col].as_f64(),
                                        cmp: match op {
                                            CmpOp::Gt => rulite_kernels::cmp_gt,
                                            CmpOp::Lt => rulite_kernels::cmp_lt,
                                            CmpOp::Eq => rulite_kernels::cmp_eq,
                                            CmpOp::Ge => rulite_kernels::cmp_ge,
                                            CmpOp::Le => rulite_kernels::cmp_le,
                                            CmpOp::Ne => |v: f64, thr: f64| v != thr,
                                        },
                                        thr: *thr,
                                    }),
                                    Conj::Between {
                                        col,
                                        lo: Lit::Num(a),
                                        hi: Lit::Num(b),
                                    } => {
                                        specs.push(PredSpec {
                                            col: t.data[col.col].as_f64(),
                                            cmp: rulite_kernels::cmp_ge,
                                            thr: *a,
                                        });
                                        specs.push(PredSpec {
                                            col: t.data[col.col].as_f64(),
                                            cmp: rulite_kernels::cmp_le,
                                            thr: *b,
                                        });
                                    }
                                    _ => unreachable!("fast path gated on numeric conjuncts"),
                                }
                            }
                            filter_agg_multi(&specs, t.data[a.col].as_f64())
                        });
                    }
                }
            }
        }
        // Single TEXT IN conjunct fast path via the L1 kernel, for
        // COUNT/SUM/MIN/MAX/AVG over one numeric column.
        let mut in_set_result: HashMap<usize, AggSet> = HashMap::new();
        if scope.tables.len() == 1 && conjs.len() == 1 {
            if let Conj::In { col, lits } = &conjs[0] {
                if scope.ty(*col) == ColTy::Text && lits.iter().all(|l| matches!(l, Lit::Text(_))) {
                    if let ColData::Txt(tc) = &scope.tables[0].1.data[col.col] {
                        let set: HashSet<u32> = lits
                            .iter()
                            .filter_map(|l| match l {
                                Lit::Text(s) => tc.dict.code(s),
                                _ => None,
                            })
                            .collect();
                        for p in proj {
                            if let Proj::Agg {
                                func,
                                arg: Some(a),
                                distinct: false,
                            } = p.proj
                            {
                                if func.is_classic() && scope.ty(a) == ColTy::Num {
                                    in_set_result.insert(
                                        a.col,
                                        filter_agg_in(
                                            &tc.codes,
                                            &set,
                                            scope.tables[0].1.data[a.col].as_f64(),
                                        ),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }

        let direct_slice = scope.tables.len() == 1 && conjs.is_empty();
        let mut gathered_cache: HashMap<ColRef, Vec<f64>> = HashMap::new();
        let mut moments_cache: HashMap<ColRef, std::result::Result<Moments, StatsError>> =
            HashMap::new();
        let mut tdigest_cache: HashMap<ColRef, std::result::Result<TDigest, TDigestError>> =
            HashMap::new();

        let mut out = Vec::new();
        for p in proj {
            match &p.proj {
                Proj::Agg {
                    func,
                    arg,
                    distinct,
                } => {
                    out.push(self.agg_for_rows(
                        scope,
                        row_count,
                        selected,
                        *func,
                        *arg,
                        *distinct,
                        direct_slice,
                        &aggsets,
                        &in_set_result,
                        &mut gathered_cache,
                        &mut moments_cache,
                        &mut tdigest_cache,
                    )?);
                }
                Proj::Col(_) => {
                    return unsupported("bare column with aggregates and no GROUP BY (SQLite would pick an arbitrary row; the subset refuses)");
                }
                Proj::Star => return unsupported("SELECT * with aggregates"),
            }
        }
        Ok(out)
    }

    /// One aggregate value over a set of joined rows.
    #[allow(clippy::too_many_arguments)]
    fn agg_for_rows(
        &self,
        scope: &Scope,
        row_count: usize,
        rows: &[(usize, usize)],
        func: AggFn,
        arg: Option<ColRef>,
        distinct: bool,
        direct_slice: bool,
        aggsets: &HashMap<usize, AggSet>,
        in_set_result: &HashMap<usize, AggSet>,
        gathered_cache: &mut HashMap<ColRef, Vec<f64>>,
        moments_cache: &mut HashMap<ColRef, std::result::Result<Moments, StatsError>>,
        tdigest_cache: &mut HashMap<ColRef, std::result::Result<TDigest, TDigestError>>,
    ) -> Result<Value> {
        let a = match arg {
            None => return Ok(Value::Num(row_count as f64)), // COUNT(*)
            Some(a) => a,
        };
        if func == AggFn::ApproxCountDistinct {
            // F4 exactness firewall: the APPROXIMATE estimate is
            // computed here, from the gathered values (dictionary
            // codes for TEXT columns), by the HyperLogLog kernel —
            // before and instead of every exact path below. It can
            // never fall through to count_distinct or an AggSet.
            let values: &[f64] = if direct_slice && a.table == 0 {
                scope.data(a).as_f64()
            } else {
                gather_cached(scope, rows, a, gathered_cache)
            };
            return Ok(Value::Num(approx_count_distinct(values)));
        }
        if func.is_stats() {
            // Route statistical aggregates exclusively to rulite-stats
            // (Sterbenz-shift exactness), caching one scan per column.
            let res = *moments_cache.entry(a).or_insert_with(|| {
                let slice: &[f64] = if direct_slice && a.table == 0 {
                    scope.data(a).as_f64()
                } else {
                    gather_cached(scope, rows, a, gathered_cache)
                };
                Moments::from_f64(slice)
            });
            return func.eval_moments(res);
        }
        if let AggFn::ApproxQuantile(q_bits) = func {
            // Route approximate quantiles exclusively to rulite-zonemap::TDigest,
            // failing closed on empty input, NaN, or invalid quantile parameters.
            if row_count == 0 {
                return Err(SqlError::Type(
                    "APPROX_QUANTILE requires at least 1 row (empty input)".into(),
                ));
            }
            let q = f64::from_bits(q_bits);
            let td_res = tdigest_cache.entry(a).or_insert_with(|| {
                let slice: &[f64] = if direct_slice && a.table == 0 {
                    scope.data(a).as_f64()
                } else {
                    gather_cached(scope, rows, a, gathered_cache)
                };
                TDigest::from_f64(slice, DEFAULT_TDIGEST_COMPRESSION)
            });
            let td = td_res.as_ref().map_err(|e| SqlError::Type(e.to_string()))?;
            return match td.quantile(q).map_err(|e| SqlError::Type(e.to_string()))? {
                Some(v) => Ok(Value::Num(v)),
                None => Err(SqlError::Type(
                    "APPROX_QUANTILE requires at least 1 row (empty input)".into(),
                )),
            };
        }
        if !distinct {
            if let Some(set) = aggsets.get(&a.col).filter(|_| a.table == 0) {
                return Ok(aggset_value(func, set));
            }
            if let Some(set) = in_set_result.get(&a.col).filter(|_| a.table == 0) {
                return Ok(aggset_value(func, set));
            }
        }
        if scope.ty(a) == ColTy::Text {
            if func == AggFn::Count {
                if distinct {
                    let codes: Vec<f64> = rows.iter().map(|&lr| scope.f64_at(a, lr)).collect();
                    return Ok(Value::Num(count_distinct(&codes) as f64));
                }
                return Ok(Value::Num(rows.len() as f64));
            }
            // MIN/MAX over TEXT compare decoded strings.
            let texts: Vec<String> = rows
                .iter()
                .map(|&lr| match scope.value_at(a, lr) {
                    Value::Text(s) => s,
                    _ => unreachable!(),
                })
                .collect();
            return Ok(agg_value(func, false, &[], Some(texts)));
        }
        // Gather the argument column through the joined rows, then
        // the kernel aggregates over it.
        let values: Vec<f64> = if rows.is_empty() {
            Vec::new()
        } else if a.table == 0 && scope.tables.len() == 1 {
            let idx: Vec<u32> = rows.iter().map(|&(l, _)| l as u32).collect();
            gather_f64(&idx, scope.data(a).as_f64())
        } else {
            rows.iter().map(|&lr| scope.f64_at(a, lr)).collect()
        };
        Ok(agg_value(func, distinct, &values, None))
    }

    /// GROUP BY mode: group the selected joined rows by key tuple,
    /// then project group keys + per-group kernel aggregates.
    fn exec_grouped(
        &self,
        scope: &Scope,
        selected: &[(usize, usize)],
        group_cols: &[ColRef],
        proj: &[ProjItem],
        _order: &[OrderTerm],
    ) -> Result<Vec<Vec<Value>>> {
        // Validate projection: plain columns must be group keys.
        for p in proj {
            if let Proj::Col(c) = p.proj {
                if !group_cols.contains(&c) {
                    return unsupported(
                        "column in SELECT that is neither a GROUP BY key nor an aggregate",
                    );
                }
            }
            if let Proj::Star = p.proj {
                return unsupported("SELECT * with GROUP BY");
            }
        }
        let mut groups: Vec<GroupRows> = Vec::new();
        let mut index: HashMap<Vec<Key>, usize> = HashMap::new();
        for &lr in selected {
            let key_vals: Vec<Value> = group_cols.iter().map(|&c| scope.value_at(c, lr)).collect();
            let key: Vec<Key> = key_vals.iter().map(key_of).collect();
            match index.get(&key) {
                Some(&gi) => groups[gi].1.push(lr),
                None => {
                    index.insert(key, groups.len());
                    groups.push((key_vals, vec![lr]));
                }
            }
        }
        let empty_map: HashMap<usize, AggSet> = HashMap::new();
        let mut gathered_cache: HashMap<ColRef, Vec<f64>> = HashMap::new();
        let mut moments_cache: HashMap<ColRef, std::result::Result<Moments, StatsError>> =
            HashMap::new();
        let mut tdigest_cache: HashMap<ColRef, std::result::Result<TDigest, TDigestError>> =
            HashMap::new();
        let mut out = Vec::new();
        for (key_vals, rows) in &groups {
            gathered_cache.clear();
            moments_cache.clear();
            tdigest_cache.clear();
            let mut row = Vec::new();
            for p in proj {
                match &p.proj {
                    Proj::Col(c) => {
                        let pos = group_cols.iter().position(|g| g == c).unwrap();
                        row.push(key_vals[pos].clone());
                    }
                    Proj::Agg {
                        func,
                        arg,
                        distinct,
                    } => {
                        row.push(self.agg_for_rows(
                            scope,
                            rows.len(),
                            rows,
                            *func,
                            *arg,
                            *distinct,
                            false,
                            &empty_map,
                            &empty_map,
                            &mut gathered_cache,
                            &mut moments_cache,
                            &mut tdigest_cache,
                        )?);
                    }
                    Proj::Star => unreachable!("rejected above"),
                }
            }
            out.push(row);
        }
        Ok(out)
    }

    /// Plain row output: project the selected rows; ORDER BY terms
    /// that reference source columns sort the source rows first,
    /// alias/ordinal terms sort the projected rows.
    fn exec_row_output(
        &self,
        scope: &Scope,
        selected: &[(usize, usize)],
        proj: &[ProjItem],
        order: &[OrderTerm],
    ) -> Result<Vec<Vec<Value>>> {
        // Expand `*`.
        let mut cols: Vec<ColRef> = Vec::new();
        for p in proj {
            match &p.proj {
                Proj::Star => {
                    for (ti, (_, t)) in scope.tables.iter().enumerate() {
                        for ci in 0..t.cols.len() {
                            cols.push(ColRef { table: ti, col: ci });
                        }
                    }
                }
                Proj::Col(c) => cols.push(*c),
                Proj::Agg { .. } => return unsupported("aggregate in row-output query"),
            }
        }
        let mut rows: Vec<((usize, usize), Vec<Value>)> = selected
            .iter()
            .map(|&lr| (lr, cols.iter().map(|&c| scope.value_at(c, lr)).collect()))
            .collect();
        // Sort by the full term list: alias/ordinal terms read the
        // projected row, column terms read the source joined row.
        let star_width: usize = scope.tables.iter().map(|(_, t)| t.cols.len()).sum();
        let alias_pos: HashMap<&str, usize> = {
            let mut m = HashMap::new();
            let mut col_off = 0usize;
            for p in proj {
                if let Some(alias) = p.alias.as_deref() {
                    m.entry(alias).or_insert(col_off);
                }
                col_off += match p.proj {
                    Proj::Star => star_width,
                    _ => 1,
                };
            }
            m
        };
        rows.sort_by(|(lr_a, out_a), (lr_b, out_b)| {
            for term in order {
                let (va, vb) = if let Some(ord) = term.ordinal {
                    (
                        out_a.get(ord).cloned().unwrap_or(Value::Null),
                        out_b.get(ord).cloned().unwrap_or(Value::Null),
                    )
                } else if let Some(alias) = &term.alias {
                    let Some(&pos) = alias_pos.get(alias.as_str()) else {
                        continue;
                    };
                    (
                        out_a.get(pos).cloned().unwrap_or(Value::Null),
                        out_b.get(pos).cloned().unwrap_or(Value::Null),
                    )
                } else if let Some(c) = term.col {
                    (scope.value_at(c, *lr_a), scope.value_at(c, *lr_b))
                } else {
                    continue;
                };
                let ord = va.cmp_key(&vb);
                let ord = if term.desc { ord.reverse() } else { ord };
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
            std::cmp::Ordering::Equal
        });
        Ok(rows.into_iter().map(|(_, r)| r).collect())
    }
}

/// Gather a numeric column once per `(group, column)` or `(query, column)`.
fn gather_cached<'c>(
    scope: &Scope,
    rows: &[(usize, usize)],
    a: ColRef,
    cache: &'c mut HashMap<ColRef, Vec<f64>>,
) -> &'c [f64] {
    cache.entry(a).or_insert_with(|| {
        if rows.is_empty() {
            Vec::new()
        } else if a.table == 0 && scope.tables.len() == 1 {
            let idx: Vec<u32> = rows.iter().map(|&(l, _)| l as u32).collect();
            gather_f64(&idx, scope.data(a).as_f64())
        } else {
            rows.iter().map(|&lr| scope.f64_at(a, lr)).collect()
        }
    })
}

/// Inner equi-join via the L2 kernel. TEXT keys are translated into
/// the left dictionary's code space first (a right-side string with
/// no left code can never match; it maps to the never-valid code -1).
fn join_pairs(scope: &Scope, lc: ColRef, rc: ColRef) -> Result<rulite_kernels::JoinPairs> {
    match (scope.ty(lc), scope.ty(rc)) {
        (ColTy::Num, ColTy::Num) => Ok(hash_join_pairs(
            scope.data(lc).as_f64(),
            scope.data(rc).as_f64(),
        )),
        (ColTy::Text, ColTy::Text) => {
            let (lt, rt) = match (scope.data(lc), scope.data(rc)) {
                (ColData::Txt(a), ColData::Txt(b)) => (a, b),
                _ => unreachable!(),
            };
            let translated: Vec<f64> = rt
                .codes
                .iter()
                .map(|&code| {
                    let s = rt.dict.value(code as u32).expect("code in dict");
                    lt.dict.code(s).map(|c| c as f64).unwrap_or(-1.0)
                })
                .collect();
            Ok(hash_join_pairs(&lt.codes, &translated))
        }
        _ => Err(SqlError::Type(
            "JOIN ON between a numeric and a TEXT column".into(),
        )),
    }
}

fn parse_join_on(expr: &Expr, scope: &Scope) -> Result<(ColRef, ColRef)> {
    match expr {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => {
            let a = expr_colref(left, scope).map_err(|_| {
                SqlError::Unsupported("JOIN ON must be an equality between two columns".into())
            })?;
            let b = expr_colref(right, scope).map_err(|_| {
                SqlError::Unsupported("JOIN ON must be an equality between two columns".into())
            })?;
            if a.table == b.table {
                return unsupported(
                    "JOIN ON columns from the same table (need one column from each side)",
                );
            }
            Ok((a, b))
        }
        Expr::BinaryOp {
            op: BinaryOperator::And,
            ..
        } => unsupported("JOIN ON with multiple conditions (single equality only, per L2)"),
        Expr::BinaryOp { .. } => {
            unsupported("JOIN ON non-equality predicate (L2 is equi-join only)")
        }
        other => unsupported(format!("JOIN ON `{other}` (single column equality only)")),
    }
}

/// English ordinal (`1st`, `2nd`, `3rd`, `4th`, …) for error messages
/// that mirror SQLite's wording.
fn ordinal_label(n: usize) -> String {
    let suffix = match (n % 10, n % 100) {
        (1, 11) => "th",
        (1, _) => "st",
        (2, 12) => "th",
        (2, _) => "nd",
        (3, 13) => "th",
        (3, _) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

fn parse_order_by(q: &Query, scope: &Scope, proj: &[ProjItem]) -> Result<Vec<OrderTerm>> {
    let mut out = Vec::new();
    if let Some(ob) = &q.order_by {
        let exprs = match &ob.kind {
            OrderByKind::Expressions(e) => e,
            OrderByKind::All(_) => return unsupported("ORDER BY ALL form"),
        };
        // Effective output width: `*` expands to every scoped column,
        // every other projection item contributes exactly one column.
        // ORDER BY ordinals are validated against it here, at bind
        // time, so the grouped path cannot panic on an out-of-range
        // index and the row path cannot silently ignore it (#269).
        let width: usize = proj
            .iter()
            .map(|p| match p.proj {
                Proj::Star => scope.tables.iter().map(|(_, t)| t.cols.len()).sum(),
                _ => 1,
            })
            .sum();
        for (ti, t) in exprs.iter().enumerate() {
            let desc = match &t.options.sort {
                Some(OrderBySort::Using(_)) => {
                    return unsupported("ORDER BY ... USING <operator> (Postgres extension)")
                }
                Some(OrderBySort::Desc) => true,
                Some(OrderBySort::Asc) | None => false,
            };
            if t.options.nulls_first.is_some() {
                return unsupported(
                    "ORDER BY ... NULLS FIRST/LAST (no NULL ordering in the subset)",
                );
            }
            match &t.expr {
                Expr::Value(v) => match &v.value {
                    SqlValue::Number(s, _) => {
                        let n: usize = s
                            .parse()
                            .map_err(|_| SqlError::Parse(format!("bad ORDER BY ordinal {s}")))?;
                        if n == 0 {
                            return Err(SqlError::Schema("ORDER BY ordinal 0".into()));
                        }
                        if n > width {
                            return Err(SqlError::Schema(format!(
                                "{} ORDER BY term out of range - should be between 1 and {width}",
                                ordinal_label(ti + 1)
                            )));
                        }
                        out.push(OrderTerm {
                            alias: None,
                            ordinal: Some(n - 1),
                            col: None,
                            desc,
                        });
                    }
                    _ => return unsupported("ORDER BY literal"),
                },
                Expr::Identifier(id) => {
                    // Alias wins (SQLite resolves output aliases first).
                    if proj
                        .iter()
                        .any(|p| p.alias.as_deref() == Some(id.value.as_str()))
                    {
                        out.push(OrderTerm {
                            alias: Some(id.value.clone()),
                            ordinal: None,
                            col: None,
                            desc,
                        });
                    } else {
                        let c = expr_colref(&t.expr, scope)?;
                        out.push(OrderTerm {
                            alias: None,
                            ordinal: None,
                            col: Some(c),
                            desc,
                        });
                    }
                }
                Expr::CompoundIdentifier(_) => {
                    let c = expr_colref(&t.expr, scope)?;
                    out.push(OrderTerm {
                        alias: None,
                        ordinal: None,
                        col: Some(c),
                        desc,
                    });
                }
                other => {
                    return unsupported(format!(
                        "ORDER BY expression `{other}` (column refs, aliases and ordinals only)"
                    ))
                }
            }
        }
    }
    Ok(out)
}

/// Sort grouped/aggregate output rows by ORDER BY terms (aliases,
/// ordinals, or GROUP BY key columns).
fn sort_output_rows(
    rows: &mut [Vec<Value>],
    order: &[OrderTerm],
    proj: &[ProjItem],
    group_cols: &[ColRef],
    _scope: &Scope,
) -> Result<()> {
    if order.is_empty() {
        return Ok(());
    }
    // Resolve every term to an output column index up front.
    let mut idx_terms: Vec<(usize, bool)> = Vec::new();
    for t in order {
        let idx = if let Some(o) = t.ordinal {
            o
        } else if let Some(a) = &t.alias {
            proj.iter()
                .position(|p| p.alias.as_deref() == Some(a.as_str()))
                .ok_or_else(|| SqlError::Schema(format!("no such ORDER BY alias {a}")))?
        } else if let Some(c) = t.col {
            // A group key column: find the projection item carrying it.
            let pos = proj
                .iter()
                .position(|p| matches!(p.proj, Proj::Col(pc) if pc == c));
            match pos {
                Some(i) => i,
                None => {
                    if group_cols.contains(&c) {
                        return unsupported("ORDER BY a GROUP BY key that is not projected (project it or alias the aggregate)");
                    }
                    return unsupported(
                        "ORDER BY a non-grouped column in an aggregate/GROUP BY query",
                    );
                }
            }
        } else {
            continue;
        };
        idx_terms.push((idx, t.desc));
    }
    rows.sort_by(|a, b| {
        for (idx, desc) in &idx_terms {
            let ord = a[*idx].cmp_key(&b[*idx]);
            let ord = if *desc { ord.reverse() } else { ord };
            if ord != std::cmp::Ordering::Equal {
                return ord;
            }
        }
        std::cmp::Ordering::Equal
    });
    Ok(())
}

fn parse_limit(q: &Query) -> Result<(Option<usize>, usize)> {
    match &q.limit_clause {
        None => Ok((None, 0)),
        Some(LimitClause::LimitOffset {
            limit,
            offset,
            limit_by,
        }) => {
            if !limit_by.is_empty() {
                return unsupported("LIMIT BY");
            }
            let lim = match limit {
                None => None,
                Some(e) => Some(limit_literal(e)?),
            };
            let off = match offset {
                None => 0,
                Some(o) => {
                    if o.rows != OffsetRows::None {
                        return unsupported("OFFSET ... ROW/ROWS");
                    }
                    limit_literal(&o.value)?
                }
            };
            Ok((lim, off))
        }
        Some(LimitClause::OffsetCommaLimit { .. }) => {
            unsupported("LIMIT offset, count (MySQL form; use LIMIT count OFFSET offset)")
        }
    }
}

fn limit_literal(e: &Expr) -> Result<usize> {
    match literal(e)? {
        Lit::Num(n) if n.is_finite() && n >= 0.0 && n == n.trunc() && n <= MAX_EXACT_INT_F64 => {
            Ok(n as usize)
        }
        _ => Err(SqlError::Schema(
            "LIMIT/OFFSET must be a non-negative integer literal".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_table_f64_matches_create_and_insert_and_validates_schema() {
        let ids = [1.0, 2.0, 3.0, 4.0];
        let cats = [10.0, 20.0, 10.0, 20.0];
        let amts = [5.0, 7.0, 11.0, 13.0];

        let mut fast = SqlDb::new();
        fast.load_table_f64(
            "events",
            &[("id", &ids), ("category", &cats), ("amount", &amts)],
        )
        .unwrap();

        let mut slow = SqlDb::new();
        slow.execute_script(
            "CREATE TABLE events (id INTEGER, category INTEGER, amount INTEGER);
             INSERT INTO events VALUES (1, 10, 5), (2, 20, 7), (3, 10, 11), (4, 20, 13);",
        )
        .unwrap();

        for q in [
            "SELECT id, category, amount FROM events ORDER BY id",
            "SELECT category, COUNT(*), SUM(amount) FROM events GROUP BY category ORDER BY category",
            "SELECT SUM(amount) FROM events WHERE id >= 2 AND id <= 3",
        ] {
            assert_eq!(fast.execute(q).unwrap(), slow.execute(q).unwrap(), "{q}");
        }
        assert_eq!(
            fast.execute("UPDATE events SET amount = 100 WHERE id = 2")
                .unwrap(),
            slow.execute("UPDATE events SET amount = 100 WHERE id = 2")
                .unwrap()
        );
        assert_eq!(
            fast.execute("SELECT SUM(amount) FROM events").unwrap(),
            slow.execute("SELECT SUM(amount) FROM events").unwrap()
        );

        assert!(matches!(
            fast.load_table_f64("", &[("a", &[1.0])]),
            Err(SqlError::Schema(_))
        ));
        assert!(matches!(
            fast.load_table_f64("empty", &[]),
            Err(SqlError::Schema(_))
        ));
        assert!(matches!(
            fast.load_table_f64("events", &[("a", &[1.0])]),
            Err(SqlError::Schema(_))
        ));
        assert!(matches!(
            fast.load_table_f64("bad_col", &[("", &[1.0])]),
            Err(SqlError::Schema(_))
        ));
        assert!(matches!(
            fast.load_table_f64("dup_col", &[("A", &[1.0]), ("a", &[2.0])]),
            Err(SqlError::Schema(_))
        ));
        assert!(matches!(
            fast.load_table_f64("mismatch", &[("a", &[1.0, 2.0]), ("b", &[1.0])]),
            Err(SqlError::Schema(_))
        ));
    }

    #[test]
    fn ast_cache_is_bounded_lru_and_reflects_mutations() {
        let mut db = SqlDb::new();
        db.load_table_f64("events", &[("id", &[1.0, 2.0]), ("amount", &[10.0, 20.0])])
            .unwrap();

        let q = "SELECT SUM(amount) FROM events";
        assert_eq!(
            db.execute(q).unwrap(),
            ExecResult::Rows(vec![vec![Value::Num(30.0)]])
        );
        assert_eq!(db.ast_cache.len(), 1);
        let first_ptr = Arc::as_ptr(&db.ast_cache.get(q).unwrap().0);

        // Mutating data must reflect in subsequent cached SELECT executions.
        db.execute("INSERT INTO events VALUES (3, 30)").unwrap();
        assert_eq!(
            db.ast_cache.len(),
            1,
            "INSERT must not enter query AST cache"
        );
        assert_eq!(
            db.execute(q).unwrap(),
            ExecResult::Rows(vec![vec![Value::Num(60.0)]])
        );
        let hit_ptr = Arc::as_ptr(&db.ast_cache.get(q).unwrap().0);
        assert_eq!(first_ptr, hit_ptr, "repeated SELECT must reuse cached AST");

        // Oversized SQL text bypasses cache.
        let padded = format!(
            "SELECT SUM(amount) FROM events{}",
            " ".repeat(MAX_CACHED_SQL_BYTES)
        );
        assert_eq!(
            db.execute(&padded).unwrap(),
            ExecResult::Rows(vec![vec![Value::Num(60.0)]])
        );
        assert_eq!(db.ast_cache.len(), 1);

        // Fill past MAX_AST_CACHE while touching `q` once so `q` survives LRU eviction.
        for i in 0..MAX_AST_CACHE {
            if i == MAX_AST_CACHE / 2 {
                let _ = db.execute(q).unwrap();
            }
            let qi = format!("SELECT id FROM events WHERE id = {i}");
            let _ = db.execute(&qi).unwrap();
        }
        assert_eq!(db.ast_cache.len(), MAX_AST_CACHE);
        assert!(
            db.ast_cache.contains_key(q),
            "recently used query should stay in LRU cache"
        );
        assert!(
            !db.ast_cache
                .contains_key("SELECT id FROM events WHERE id = 0"),
            "oldest untouched query should be evicted"
        );
    }
}
