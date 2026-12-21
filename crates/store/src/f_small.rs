//! F-small (#13): Generated columns and snapshot/table TTL at the L4 commit path.
//!
//! - Generated columns are defined as pure, deterministic frame expressions over
//!   sibling `f64` columns and materialised by the writer at register / append /
//!   update commit time — never computed at read time.
//! - Snapshot and table TTL policies are enforced by the L4 commit path so
//!   expired history snapshots and expired tables are dropped on commit and
//!   unreachable by readers pinning a later epoch.

use crate::{ColKind, Column, ColumnDef, Result, StoreError};

/// Comparison operator used by predicate-based generated column expressions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GenPredOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl GenPredOp {
    pub(crate) fn token(self) -> &'static str {
        match self {
            GenPredOp::Eq => "eq",
            GenPredOp::Ne => "ne",
            GenPredOp::Lt => "lt",
            GenPredOp::Le => "le",
            GenPredOp::Gt => "gt",
            GenPredOp::Ge => "ge",
        }
    }

    pub(crate) fn parse(tok: &str) -> Result<Self> {
        match tok {
            "eq" => Ok(GenPredOp::Eq),
            "ne" => Ok(GenPredOp::Ne),
            "lt" => Ok(GenPredOp::Lt),
            "le" => Ok(GenPredOp::Le),
            "gt" => Ok(GenPredOp::Gt),
            "ge" => Ok(GenPredOp::Ge),
            _ => Err(StoreError::Corrupt(format!("bad gen pred op {tok}"))),
        }
    }

    #[inline]
    pub(crate) fn eval(self, lhs: f64, rhs: f64) -> bool {
        match self {
            GenPredOp::Eq => lhs == rhs,
            GenPredOp::Ne => lhs != rhs,
            GenPredOp::Lt => lhs < rhs,
            GenPredOp::Le => lhs <= rhs,
            GenPredOp::Gt => lhs > rhs,
            GenPredOp::Ge => lhs >= rhs,
        }
    }
}

/// Pure, deterministic frame expression over sibling `f64` columns.
/// Materialised into a normal persisted `Column::F64` at commit time.
#[derive(Clone, Debug, PartialEq)]
pub enum GeneratedExpr {
    /// `col[left] + col[right]`
    Add { left: usize, right: usize },
    /// `col[left] - col[right]`
    Sub { left: usize, right: usize },
    /// `col[left] * col[right]`
    Mul { left: usize, right: usize },
    /// `col[col] * scale + offset`
    ScaleAdd { col: usize, scale: f64, offset: f64 },
    /// `1.0` if `col[col] op value`, else `0.0`
    PredMask {
        col: usize,
        op: GenPredOp,
        value: f64,
    },
    /// Frame `SelectZero`: `col[value_col]` if `col[cond_col] op value`, else `0.0`
    SelectZero {
        cond_col: usize,
        op: GenPredOp,
        value: f64,
        value_col: usize,
    },
}

/// Registered generated column metadata for one table column.
#[derive(Clone, Debug, PartialEq)]
pub struct GeneratedCol {
    pub col_index: usize,
    pub name: String,
    pub expr: GeneratedExpr,
}

/// Table-level TTL policy persisted in MANIFEST v5.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableTtl {
    pub ttl_ms: u64,
    pub expires_at_ms: u64,
}

pub(crate) fn validate_generated_expr(
    expr: &GeneratedExpr,
    defs: &[ColumnDef],
    max_col_exclusive: usize,
) -> Result<()> {
    let check_f64 = |ci: usize, label: &str| -> Result<()> {
        if ci >= max_col_exclusive {
            return Err(StoreError::Schema(format!(
                "generated column {label} source {ci} must precede target column {max_col_exclusive}"
            )));
        }
        match defs.get(ci) {
            Some(d) if d.kind == ColKind::F64 => Ok(()),
            Some(_) => Err(StoreError::Schema(format!(
                "generated column {label} source {ci} must be f64"
            ))),
            None => Err(StoreError::Schema(format!(
                "generated column {label} source {ci} out of range"
            ))),
        }
    };
    let check_finite = |v: f64, label: &str| -> Result<()> {
        if !v.is_finite() {
            return Err(StoreError::Schema(format!(
                "generated column {label} constant must be finite"
            )));
        }
        Ok(())
    };
    match *expr {
        GeneratedExpr::Add { left, right }
        | GeneratedExpr::Sub { left, right }
        | GeneratedExpr::Mul { left, right } => {
            check_f64(left, "left")?;
            check_f64(right, "right")
        }
        GeneratedExpr::ScaleAdd { col, scale, offset } => {
            check_f64(col, "input")?;
            check_finite(scale, "scale")?;
            check_finite(offset, "offset")
        }
        GeneratedExpr::PredMask { col, value, .. } => {
            check_f64(col, "predicate")?;
            check_finite(value, "predicate")
        }
        GeneratedExpr::SelectZero {
            cond_col,
            value,
            value_col,
            ..
        } => {
            check_f64(cond_col, "cond")?;
            check_f64(value_col, "value")?;
            check_finite(value, "predicate")
        }
    }
}

/// Evaluate a generated expression over `columns[..]` for rows `start..end`.
/// Caller must have validated source column indices and row counts.
pub(crate) fn eval_generated_range(
    expr: &GeneratedExpr,
    columns: &[Column],
    start: usize,
    end: usize,
) -> Vec<f64> {
    let len = end.saturating_sub(start);
    let mut out = Vec::with_capacity(len);
    match *expr {
        GeneratedExpr::Add { left, right } => {
            let a = &columns[left].as_f64()[start..end];
            let b = &columns[right].as_f64()[start..end];
            for i in 0..len {
                out.push(a[i] + b[i]);
            }
        }
        GeneratedExpr::Sub { left, right } => {
            let a = &columns[left].as_f64()[start..end];
            let b = &columns[right].as_f64()[start..end];
            for i in 0..len {
                out.push(a[i] - b[i]);
            }
        }
        GeneratedExpr::Mul { left, right } => {
            let a = &columns[left].as_f64()[start..end];
            let b = &columns[right].as_f64()[start..end];
            for i in 0..len {
                out.push(a[i] * b[i]);
            }
        }
        GeneratedExpr::ScaleAdd { col, scale, offset } => {
            let a = &columns[col].as_f64()[start..end];
            for &x in a {
                out.push(x * scale + offset);
            }
        }
        GeneratedExpr::PredMask { col, op, value } => {
            let a = &columns[col].as_f64()[start..end];
            for &x in a {
                out.push(if op.eval(x, value) { 1.0 } else { 0.0 });
            }
        }
        GeneratedExpr::SelectZero {
            cond_col,
            op,
            value,
            value_col,
        } => {
            let c = &columns[cond_col].as_f64()[start..end];
            let v = &columns[value_col].as_f64()[start..end];
            for i in 0..len {
                out.push(if op.eval(c[i], value) { v[i] } else { 0.0 });
            }
        }
    }
    out
}

pub(crate) fn render_gen_line(tid: u64, g: &GeneratedCol) -> String {
    match g.expr {
        GeneratedExpr::Add { left, right } => {
            format!("gen {tid} {} {} add {left} {right}\n", g.col_index, g.name)
        }
        GeneratedExpr::Sub { left, right } => {
            format!("gen {tid} {} {} sub {left} {right}\n", g.col_index, g.name)
        }
        GeneratedExpr::Mul { left, right } => {
            format!("gen {tid} {} {} mul {left} {right}\n", g.col_index, g.name)
        }
        GeneratedExpr::ScaleAdd { col, scale, offset } => format!(
            "gen {tid} {} {} scaleadd {col} {:016x} {:016x}\n",
            g.col_index,
            g.name,
            scale.to_bits(),
            offset.to_bits()
        ),
        GeneratedExpr::PredMask { col, op, value } => format!(
            "gen {tid} {} {} pred {col} {} {:016x}\n",
            g.col_index,
            g.name,
            op.token(),
            value.to_bits()
        ),
        GeneratedExpr::SelectZero {
            cond_col,
            op,
            value,
            value_col,
        } => format!(
            "gen {tid} {} {} selectzero {cond_col} {} {:016x} {value_col}\n",
            g.col_index,
            g.name,
            op.token(),
            value.to_bits()
        ),
    }
}

fn parse_f64_hex(tok: &str) -> Result<f64> {
    let bits = u64::from_str_radix(tok, 16)
        .map_err(|_| StoreError::Corrupt(format!("bad f64 hex {tok}")))?;
    let v = f64::from_bits(bits);
    if !v.is_finite() {
        return Err(StoreError::Corrupt("non-finite generated constant".into()));
    }
    Ok(v)
}

pub(crate) fn parse_gen_tokens(rest: &[&str]) -> Result<(u64, GeneratedCol)> {
    let parse_u64 = |s: &str| {
        s.parse::<u64>()
            .map_err(|_| StoreError::Corrupt("bad gen table id".into()))
    };
    let parse_usize = |s: &str| {
        s.parse::<usize>()
            .map_err(|_| StoreError::Corrupt("bad gen col index".into()))
    };
    match rest {
        [tid, ci, name, "add", l, r] => Ok((
            parse_u64(tid)?,
            GeneratedCol {
                col_index: parse_usize(ci)?,
                name: (*name).to_string(),
                expr: GeneratedExpr::Add {
                    left: parse_usize(l)?,
                    right: parse_usize(r)?,
                },
            },
        )),
        [tid, ci, name, "sub", l, r] => Ok((
            parse_u64(tid)?,
            GeneratedCol {
                col_index: parse_usize(ci)?,
                name: (*name).to_string(),
                expr: GeneratedExpr::Sub {
                    left: parse_usize(l)?,
                    right: parse_usize(r)?,
                },
            },
        )),
        [tid, ci, name, "mul", l, r] => Ok((
            parse_u64(tid)?,
            GeneratedCol {
                col_index: parse_usize(ci)?,
                name: (*name).to_string(),
                expr: GeneratedExpr::Mul {
                    left: parse_usize(l)?,
                    right: parse_usize(r)?,
                },
            },
        )),
        [tid, ci, name, "scaleadd", col, s_hex, o_hex] => Ok((
            parse_u64(tid)?,
            GeneratedCol {
                col_index: parse_usize(ci)?,
                name: (*name).to_string(),
                expr: GeneratedExpr::ScaleAdd {
                    col: parse_usize(col)?,
                    scale: parse_f64_hex(s_hex)?,
                    offset: parse_f64_hex(o_hex)?,
                },
            },
        )),
        [tid, ci, name, "pred", col, op, v_hex] => Ok((
            parse_u64(tid)?,
            GeneratedCol {
                col_index: parse_usize(ci)?,
                name: (*name).to_string(),
                expr: GeneratedExpr::PredMask {
                    col: parse_usize(col)?,
                    op: GenPredOp::parse(op)?,
                    value: parse_f64_hex(v_hex)?,
                },
            },
        )),
        [tid, ci, name, "selectzero", cond_col, op, v_hex, val_col] => Ok((
            parse_u64(tid)?,
            GeneratedCol {
                col_index: parse_usize(ci)?,
                name: (*name).to_string(),
                expr: GeneratedExpr::SelectZero {
                    cond_col: parse_usize(cond_col)?,
                    op: GenPredOp::parse(op)?,
                    value: parse_f64_hex(v_hex)?,
                    value_col: parse_usize(val_col)?,
                },
            },
        )),
        _ => Err(StoreError::Corrupt("bad gen manifest line".into())),
    }
}
