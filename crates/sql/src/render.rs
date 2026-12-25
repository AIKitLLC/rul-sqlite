//! Parameterized, SQLi-immune SQL renderer for Postgres, DuckDB, and SQLite.
//!
//! Renders typed table DDL ([`render_table_ddl`]) and L3-subset `SELECT` queries
//! ([`render_select_query`]) with:
//! - ANSI double-quoted identifiers (`"` escaped as `""`; empty identifiers and
//!   identifiers containing NUL `'\0'` rejected with [`SqlError::Schema`]);
//! - strict positional parameter binding (`$1, $2, ...` for
//!   [`RenderDialect::Postgres`]; `?1, ?2, ...` for [`RenderDialect::DuckDb`]
//!   and [`RenderDialect::Sqlite`]) for every literal value, including `IN`
//!   list items, `BETWEEN` bounds, `LIMIT`, and `OFFSET`;
//! - zero inline untrusted literal interpolation and zero silent passthrough of
//!   unsupported SQL constructs.
//!
//! Pure Rust with zero new dependencies and full `wasm32-unknown-unknown`
//! compatibility.

use std::collections::HashSet;

use sqlparser::ast::*;
use sqlparser::dialect::SQLiteDialect;
use sqlparser::parser::Parser;

use crate::{unsupported, ColTy, Result, SqlError, SqlValue, Table, Value};

/// Maximum integer magnitude exactly representable in IEEE-754 `f64` (`2^53`).
const MAX_EXACT_INT_F64: f64 = 9_007_199_254_740_992.0;

/// Target SQL dialect for parameterized rendering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderDialect {
    /// PostgreSQL (`$1`, `$2`, ..., `DOUBLE PRECISION`).
    Postgres,
    /// DuckDB (`?1`, `?2`, ..., `DOUBLE`).
    DuckDb,
    /// SQLite (`?1`, `?2`, ..., `REAL`).
    Sqlite,
}

impl RenderDialect {
    fn num_type_sql(self) -> &'static str {
        match self {
            RenderDialect::Postgres => "DOUBLE PRECISION",
            RenderDialect::DuckDb => "DOUBLE",
            RenderDialect::Sqlite => "REAL",
        }
    }

    fn placeholder(self, one_based_index: usize) -> String {
        match self {
            RenderDialect::Postgres => format!("${one_based_index}"),
            RenderDialect::DuckDb | RenderDialect::Sqlite => format!("?{one_based_index}"),
        }
    }
}

/// A rendered SQL statement paired with its ordered bind parameters.
///
/// Placeholder indices in `sql` are 1-based (`$1` / `?1`) and map directly to
/// `params[index - 1]`.
#[derive(Clone, Debug, PartialEq)]
pub struct RenderedSql {
    pub sql: String,
    pub params: Vec<Value>,
}

/// Validate and ANSI-quote a SQL identifier using double quotes (`"` -> `""`).
///
/// Rejects empty identifiers and any identifier containing NUL (`'\0'`) with
/// [`SqlError::Schema`].
fn quote_ident(name: &str) -> Result<String> {
    if name.is_empty() {
        return Err(SqlError::Schema("empty identifier".into()));
    }
    if name.contains('\0') {
        return Err(SqlError::Schema(
            "identifier must not contain NUL byte".into(),
        ));
    }
    let mut out = String::with_capacity(name.len() + 2);
    out.push('"');
    for ch in name.chars() {
        if ch == '"' {
            out.push('"');
        }
        out.push(ch);
    }
    out.push('"');
    Ok(out)
}

/// Render a [`Table`]'s schema as a dialect-appropriate `CREATE TABLE` DDL
/// statement with safely quoted identifiers.
///
/// Type mapping:
/// - [`ColTy::Num`] -> `DOUBLE PRECISION` (Postgres), `DOUBLE` (DuckDB),
///   `REAL` (SQLite)
/// - [`ColTy::Text`] -> `TEXT` (all dialects)
pub fn render_table_ddl(table: &Table, dialect: RenderDialect) -> Result<String> {
    let table_name = quote_ident(&table.name)?;
    if table.cols.is_empty() {
        return Err(SqlError::Schema(
            "table must have at least one column".into(),
        ));
    }
    let mut seen = HashSet::with_capacity(table.cols.len());
    let mut cols_sql = Vec::with_capacity(table.cols.len());
    for (col_name, ty) in &table.cols {
        let quoted_col = quote_ident(col_name)?;
        if !seen.insert(col_name.to_ascii_lowercase()) {
            return Err(SqlError::Schema(format!("duplicate column {col_name}")));
        }
        let ty_sql = match ty {
            ColTy::Num => dialect.num_type_sql(),
            ColTy::Text => "TEXT",
        };
        cols_sql.push(format!("{quoted_col} {ty_sql}"));
    }
    Ok(format!(
        "CREATE TABLE {table_name} ({})",
        cols_sql.join(", ")
    ))
}

/// Parse a single L3-subset `SELECT` statement and render it as parameterized
/// SQL with zero inline untrusted literal interpolation.
///
/// Rejects multi-statement inputs, non-`SELECT` statements, and any construct
/// outside the supported L3 subset with typed [`SqlError::Parse`],
/// [`SqlError::Schema`], [`SqlError::Type`], or [`SqlError::Unsupported`]
/// errors.
pub fn render_select_query(sql: &str, dialect: RenderDialect) -> Result<RenderedSql> {
    let stmts =
        Parser::parse_sql(&SQLiteDialect {}, sql).map_err(|e| SqlError::Parse(e.to_string()))?;
    if stmts.len() != 1 {
        return Err(SqlError::Parse(format!(
            "expected exactly one statement, got {}",
            stmts.len()
        )));
    }
    let stmt = &stmts[0];
    let query = match stmt {
        Statement::Query(q) => q,
        other => {
            return unsupported(format!(
                "statement {} in render_select_query (only SELECT is supported)",
                crate::stmt_kind(other)
            ));
        }
    };
    let mut r = Renderer {
        dialect,
        params: Vec::new(),
    };
    let rendered = r.render_query(query)?;
    Ok(RenderedSql {
        sql: rendered,
        params: r.params,
    })
}

struct Renderer {
    dialect: RenderDialect,
    params: Vec<Value>,
}

impl Renderer {
    fn bind(&mut self, value: Value) -> String {
        self.params.push(value);
        self.dialect.placeholder(self.params.len())
    }

    fn bind_literal(&mut self, expr: &Expr) -> Result<String> {
        let val = extract_literal(expr)?;
        Ok(self.bind(val))
    }

    fn render_query(&mut self, q: &Query) -> Result<String> {
        if q.with.is_some() {
            return unsupported("WITH / CTE");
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
        let sel = match &*q.body {
            SetExpr::Select(s) => s,
            SetExpr::Values(_) => return unsupported("bare VALUES query"),
            other => {
                return unsupported(format!(
                "set operation / compound query `{other}` (UNION/INTERSECT/EXCEPT are unsupported)"
            ))
            }
        };

        let mut sql = self.render_select(sel)?;

        if let Some(ob) = &q.order_by {
            let proj_width = if sel
                .projection
                .iter()
                .any(|item| matches!(item, SelectItem::Wildcard(_)))
            {
                None
            } else {
                Some(sel.projection.len())
            };
            sql.push(' ');
            sql.push_str(&render_order_by(ob, proj_width)?);
        }

        if let Some(limit_clause) = &q.limit_clause {
            match limit_clause {
                LimitClause::LimitOffset {
                    limit,
                    offset,
                    limit_by,
                } => {
                    if !limit_by.is_empty() {
                        return unsupported("LIMIT BY");
                    }
                    if let Some(lim_expr) = limit {
                        let n = extract_non_neg_int_literal(lim_expr)?;
                        let ph = self.bind(Value::Num(n));
                        sql.push_str(" LIMIT ");
                        sql.push_str(&ph);
                    }
                    if let Some(off) = offset {
                        if off.rows != OffsetRows::None {
                            return unsupported("OFFSET ... ROW/ROWS");
                        }
                        let n = extract_non_neg_int_literal(&off.value)?;
                        let ph = self.bind(Value::Num(n));
                        sql.push_str(" OFFSET ");
                        sql.push_str(&ph);
                    }
                }
                LimitClause::OffsetCommaLimit { .. } => {
                    return unsupported("LIMIT offset, count (use LIMIT count OFFSET offset)");
                }
            }
        }

        Ok(sql)
    }

    fn render_select(&mut self, sel: &Select) -> Result<String> {
        if sel.having.is_some() {
            return unsupported("HAVING");
        }
        if !sel.named_window.is_empty() {
            return unsupported("WINDOW clause");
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

        let distinct_sql = match &sel.distinct {
            None | Some(Distinct::All) => "",
            Some(Distinct::Distinct) => "DISTINCT ",
            Some(Distinct::On(_)) => return unsupported("SELECT DISTINCT ON"),
        };

        if sel.projection.is_empty() {
            return Err(SqlError::Parse("empty SELECT projection".into()));
        }
        let mut proj_parts = Vec::with_capacity(sel.projection.len());
        for item in &sel.projection {
            proj_parts.push(render_select_item(item)?);
        }

        if sel.from.len() != 1 {
            return unsupported(
                "SELECT without FROM, or comma joins (expected exactly one FROM item with at most one JOIN)",
            );
        }
        let twj = &sel.from[0];
        let mut from_sql = render_table_factor(&twj.relation)?;
        if twj.joins.len() > 1 {
            return unsupported("multi-way JOIN (only one two-table inner equi-join is supported)");
        }
        if let Some(join) = twj.joins.first() {
            if join.global {
                return unsupported("GLOBAL JOIN");
            }
            let right_sql = render_table_factor(&join.relation)?;
            let constraint = match &join.join_operator {
                JoinOperator::Join(c) | JoinOperator::Inner(c) => c,
                JoinOperator::Left(_) | JoinOperator::LeftOuter(_) => {
                    return unsupported("LEFT [OUTER] JOIN (only inner equi-join is supported)");
                }
                JoinOperator::Right(_)
                | JoinOperator::RightOuter(_)
                | JoinOperator::FullOuter(_) => {
                    return unsupported(
                        "RIGHT/FULL OUTER JOIN (only inner equi-join is supported)",
                    );
                }
                JoinOperator::CrossJoin(_) | JoinOperator::CrossApply => {
                    return unsupported("CROSS JOIN (only inner equi-join is supported)");
                }
                other => return unsupported(format!("join type {other:?}")),
            };
            let on_expr = match constraint {
                JoinConstraint::On(e) => e,
                JoinConstraint::Using(_) | JoinConstraint::UsingAlias(..) => {
                    return unsupported("JOIN ... USING (use ON a.x = b.y)");
                }
                JoinConstraint::Natural => return unsupported("NATURAL JOIN"),
                JoinConstraint::None => return unsupported("JOIN without ON"),
            };
            let on_sql = render_join_on(on_expr)?;
            from_sql.push_str(" INNER JOIN ");
            from_sql.push_str(&right_sql);
            from_sql.push_str(" ON ");
            from_sql.push_str(&on_sql);
        }

        let mut sql = format!(
            "SELECT {distinct_sql}{} FROM {from_sql}",
            proj_parts.join(", ")
        );

        if let Some(where_expr) = &sel.selection {
            let mut conjs = Vec::new();
            self.render_where(where_expr, &mut conjs)?;
            sql.push_str(" WHERE ");
            sql.push_str(&conjs.join(" AND "));
        }

        match &sel.group_by {
            GroupByExpr::Expressions(exprs, mods) => {
                if !mods.is_empty() {
                    return unsupported("GROUP BY modifiers (ROLLUP/CUBE/GROUPING SETS)");
                }
                if !exprs.is_empty() {
                    let mut group_parts = Vec::with_capacity(exprs.len());
                    for e in exprs {
                        group_parts.push(render_colref(e)?);
                    }
                    sql.push_str(" GROUP BY ");
                    sql.push_str(&group_parts.join(", "));
                }
            }
            GroupByExpr::All(_) => return unsupported("GROUP BY ALL"),
        }

        Ok(sql)
    }

    fn render_where(&mut self, expr: &Expr, out: &mut Vec<String>) -> Result<()> {
        match expr {
            Expr::BinaryOp {
                left,
                op: BinaryOperator::And,
                right,
            } => {
                self.render_where(left, out)?;
                self.render_where(right, out)?;
                Ok(())
            }
            Expr::BinaryOp {
                op: BinaryOperator::Or,
                ..
            } => unsupported("OR in WHERE (AND-composition only)"),
            Expr::BinaryOp { left, op, right } => {
                let cmp = match op {
                    BinaryOperator::Eq => "=",
                    BinaryOperator::NotEq => "<>",
                    BinaryOperator::Lt => "<",
                    BinaryOperator::LtEq => "<=",
                    BinaryOperator::Gt => ">",
                    BinaryOperator::GtEq => ">=",
                    other => return unsupported(format!("operator {other} in WHERE")),
                };
                if let Some(col_sql) = try_render_colref(left)? {
                    let ph = self.bind_literal(right)?;
                    out.push(format!("{col_sql} {cmp} {ph}"));
                    return Ok(());
                }
                if let Some(col_sql) = try_render_colref(right)? {
                    let ph = self.bind_literal(left)?;
                    let flipped = match op {
                        BinaryOperator::Eq => "=",
                        BinaryOperator::NotEq => "<>",
                        BinaryOperator::Lt => ">",
                        BinaryOperator::LtEq => ">=",
                        BinaryOperator::Gt => "<",
                        BinaryOperator::GtEq => "<=",
                        _ => unreachable!(),
                    };
                    out.push(format!("{col_sql} {flipped} {ph}"));
                    return Ok(());
                }
                if matches!(&**left, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
                    && matches!(&**right, Expr::Identifier(_) | Expr::CompoundIdentifier(_))
                {
                    return unsupported(
                        "column-to-column comparison in WHERE (only JOIN ON compares two columns)",
                    );
                }
                unsupported(format!(
                    "WHERE predicate `{expr}` (expected column <op> literal)"
                ))
            }
            Expr::In {
                expr,
                target,
                negated,
                ..
            } => {
                if *negated {
                    return unsupported("NOT IN");
                }
                let list = match target {
                    InTarget::List(list) => list,
                    InTarget::Subquery(_) => return unsupported("subquery in WHERE"),
                    other => {
                        return unsupported(format!(
                            "IN {other} (only a literal list is supported)"
                        ))
                    }
                };
                let col_sql = render_colref(expr)?;
                if list.is_empty() {
                    // Valid ANSI boolean literal across Postgres, DuckDB, and SQLite;
                    // avoids Postgres/DuckDB syntax error on `IN ()` with zero user data.
                    out.push("FALSE".to_string());
                    return Ok(());
                }
                let mut phs = Vec::with_capacity(list.len());
                for item in list {
                    phs.push(self.bind_literal(item)?);
                }
                out.push(format!("{col_sql} IN ({})", phs.join(", ")));
                Ok(())
            }
            Expr::Between {
                expr,
                negated,
                low,
                high,
            } => {
                if *negated {
                    return unsupported("NOT BETWEEN");
                }
                let col_sql = render_colref(expr)?;
                let lo_ph = self.bind_literal(low)?;
                let hi_ph = self.bind_literal(high)?;
                out.push(format!("{col_sql} BETWEEN {lo_ph} AND {hi_ph}"));
                Ok(())
            }
            Expr::Like { .. } | Expr::ILike { .. } => unsupported("LIKE in WHERE"),
            Expr::IsNull(_) | Expr::IsNotNull(_) => unsupported("IS [NOT] NULL in WHERE"),
            Expr::UnaryOp {
                op: UnaryOperator::Not,
                ..
            } => unsupported("NOT in WHERE"),
            Expr::Exists { .. } | Expr::Subquery(_) => unsupported("subquery in WHERE"),
            other => unsupported(format!("WHERE predicate `{other}`")),
        }
    }
}

fn extract_literal(expr: &Expr) -> Result<Value> {
    match expr {
        Expr::Value(v) => match &v.value {
            SqlValue::Number(s, _) => {
                let n = s
                    .parse::<f64>()
                    .map_err(|_| SqlError::Parse(format!("bad number literal {s}")))?;
                if !n.is_finite() {
                    return Err(SqlError::Parse(format!("non-finite number literal {s}")));
                }
                Ok(Value::Num(n))
            }
            SqlValue::SingleQuotedString(s) => Ok(Value::Text(s.clone())),
            SqlValue::Null => unsupported("NULL literal"),
            other => unsupported(format!("literal {other}")),
        },
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => match extract_literal(expr)? {
            Value::Num(n) => Ok(Value::Num(-n)),
            Value::Text(_) | Value::Null => {
                Err(SqlError::Type("cannot negate a non-numeric literal".into()))
            }
        },
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr,
        } => extract_literal(expr),
        other => unsupported(format!(
            "expression `{other}` (only literals and column refs are supported)"
        )),
    }
}

fn extract_non_neg_int_literal(expr: &Expr) -> Result<f64> {
    match extract_literal(expr)? {
        Value::Num(n) if n.is_finite() && n >= 0.0 && n == n.trunc() && n <= MAX_EXACT_INT_F64 => {
            Ok(n)
        }
        _ => Err(SqlError::Schema(
            "LIMIT/OFFSET must be a non-negative integer literal".into(),
        )),
    }
}

fn single_object_name(name: &ObjectName) -> Result<String> {
    if name.0.len() != 1 {
        return unsupported(format!("qualified object name {name}"));
    }
    match &name.0[0] {
        ObjectNamePart::Identifier(id) => Ok(id.value.clone()),
        ObjectNamePart::Function(_) => unsupported(format!("object name function {name}")),
    }
}

fn render_table_factor(tf: &TableFactor) -> Result<String> {
    match tf {
        TableFactor::Table {
            name,
            alias,
            args,
            with_hints,
            version,
            with_ordinality,
            partitions,
            json_path,
            sample,
            index_directives,
            inheritance,
        } => {
            if args.is_some() {
                return unsupported("table function in FROM");
            }
            if !with_hints.is_empty()
                || version.is_some()
                || *with_ordinality
                || !partitions.is_empty()
                || json_path.is_some()
                || sample.is_some()
                || !index_directives.is_empty()
                || inheritance.is_some()
            {
                return unsupported("table modifier in FROM");
            }
            let raw_name = single_object_name(name)?;
            let mut sql = quote_ident(&raw_name)?;
            if let Some(a) = alias {
                if !a.columns.is_empty() {
                    return unsupported("table alias column list in FROM");
                }
                sql.push_str(" AS ");
                sql.push_str(&quote_ident(&a.name.value)?);
            }
            Ok(sql)
        }
        TableFactor::Derived { .. } => unsupported("subquery in FROM (derived table)"),
        other => unsupported(format!("FROM item {other}")),
    }
}

fn try_render_colref(expr: &Expr) -> Result<Option<String>> {
    match expr {
        Expr::Identifier(id) => Ok(Some(quote_ident(&id.value)?)),
        Expr::CompoundIdentifier(parts) => match parts.len() {
            1 => Ok(Some(quote_ident(&parts[0].value)?)),
            2 => Ok(Some(format!(
                "{}.{}",
                quote_ident(&parts[0].value)?,
                quote_ident(&parts[1].value)?
            ))),
            _ => unsupported("qualified column name with more than two parts"),
        },
        _ => Ok(None),
    }
}

fn render_colref(expr: &Expr) -> Result<String> {
    match try_render_colref(expr)? {
        Some(sql) => Ok(sql),
        None => unsupported(format!(
            "expression `{expr}` (only column refs are supported here)"
        )),
    }
}

fn render_join_on(expr: &Expr) -> Result<String> {
    match expr {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Eq,
            right,
        } => {
            let l_sql = render_colref(left).map_err(|e| match e {
                SqlError::Schema(_) => e,
                _ => {
                    SqlError::Unsupported("JOIN ON must be an equality between two columns".into())
                }
            })?;
            let r_sql = render_colref(right).map_err(|e| match e {
                SqlError::Schema(_) => e,
                _ => {
                    SqlError::Unsupported("JOIN ON must be an equality between two columns".into())
                }
            })?;
            if let (Expr::CompoundIdentifier(lp), Expr::CompoundIdentifier(rp)) =
                (left.as_ref(), right.as_ref())
            {
                if lp.len() == 2 && rp.len() == 2 && lp[0].value.eq_ignore_ascii_case(&rp[0].value)
                {
                    return unsupported(
                        "JOIN ON columns from the same table (need one column from each side)",
                    );
                }
            }
            Ok(format!("{l_sql} = {r_sql}"))
        }
        Expr::BinaryOp {
            op: BinaryOperator::And,
            ..
        } => unsupported("JOIN ON with multiple conditions (single equality only)"),
        Expr::BinaryOp { .. } => unsupported("JOIN ON non-equality predicate"),
        other => unsupported(format!("JOIN ON `{other}` (single column equality only)")),
    }
}

fn render_select_item(item: &SelectItem) -> Result<String> {
    match item {
        SelectItem::UnnamedExpr(e) => render_proj_expr(e),
        SelectItem::ExprWithAlias { expr, alias } => {
            let expr_sql = render_proj_expr(expr)?;
            let alias_sql = quote_ident(&alias.value)?;
            Ok(format!("{expr_sql} AS {alias_sql}"))
        }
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
            Ok("*".to_string())
        }
        SelectItem::QualifiedWildcard(_, _) => unsupported("qualified wildcard (t.*) in SELECT"),
        SelectItem::ExprWithAliases { .. } => {
            unsupported("multi-alias projection (expr AS (a, b)) in SELECT")
        }
    }
}

fn render_proj_expr(e: &Expr) -> Result<String> {
    match e {
        Expr::Function(f) => render_agg_function(f),
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => render_colref(e),
        other => unsupported(format!(
            "expression `{other}` in SELECT (only column refs and COUNT/SUM/MIN/MAX/AVG)"
        )),
    }
}

fn render_agg_function(f: &Function) -> Result<String> {
    let fname = single_object_name(&f.name)?.to_ascii_uppercase();
    if !matches!(fname.as_str(), "COUNT" | "SUM" | "MIN" | "MAX" | "AVG") {
        return unsupported(format!(
            "function {fname}() (only COUNT/SUM/MIN/MAX/AVG are supported)"
        ));
    }
    if f.over.is_some() {
        return unsupported(format!("window function {fname}() OVER (...)"));
    }
    if f.filter.is_some()
        || !f.within_group.is_empty()
        || f.null_treatment.is_some()
        || f.uses_odbc_syntax
        || !matches!(f.parameters, FunctionArguments::None)
    {
        return unsupported(format!("function modifier on {fname}()"));
    }
    let list = match &f.args {
        FunctionArguments::List(l) => l,
        FunctionArguments::Subquery(_) => return unsupported("subquery as function argument"),
        FunctionArguments::None => {
            return Err(SqlError::Schema(format!(
                "{fname}() takes exactly one argument"
            )));
        }
    };
    if !list.clauses.is_empty() {
        return unsupported(format!("argument clause inside {fname}()"));
    }
    let is_distinct = match list.duplicate_treatment {
        None | Some(DuplicateTreatment::All) => false,
        Some(DuplicateTreatment::Distinct) => true,
    };
    if is_distinct && fname != "COUNT" {
        return unsupported(format!(
            "{fname}(DISTINCT ...) (only COUNT(DISTINCT ...) is supported)"
        ));
    }
    if list.args.len() != 1 {
        return Err(SqlError::Schema(format!(
            "{fname}() takes exactly one argument"
        )));
    }
    let arg_expr = match &list.args[0] {
        FunctionArg::Unnamed(arg) => arg,
        FunctionArg::ExprNamed { .. } | FunctionArg::Named { .. } => {
            return unsupported(format!("named argument in {fname}()"));
        }
    };
    match arg_expr {
        FunctionArgExpr::Wildcard | FunctionArgExpr::Expr(Expr::Wildcard(_)) => {
            if fname == "COUNT" && !is_distinct {
                Ok("COUNT(*)".to_string())
            } else {
                unsupported(format!("{fname}(*)"))
            }
        }
        FunctionArgExpr::Expr(inner) => {
            let col_sql = render_colref(inner)?;
            if is_distinct {
                Ok(format!("COUNT(DISTINCT {col_sql})"))
            } else {
                Ok(format!("{fname}({col_sql})"))
            }
        }
        other => unsupported(format!("function argument `{other}`")),
    }
}

fn render_order_by(ob: &OrderBy, proj_width: Option<usize>) -> Result<String> {
    if ob.interpolate.is_some() {
        return unsupported("ORDER BY ... INTERPOLATE");
    }
    let exprs = match &ob.kind {
        OrderByKind::Expressions(e) => e,
        OrderByKind::All(_) => return unsupported("ORDER BY ALL"),
    };
    let mut parts = Vec::with_capacity(exprs.len());
    for term in exprs {
        if term.options.nulls_first.is_some() {
            return unsupported("ORDER BY ... NULLS FIRST/LAST");
        }
        if term.with_fill.is_some() {
            return unsupported("ORDER BY ... WITH FILL");
        }
        let dir_sql = match &term.options.sort {
            Some(OrderBySort::Using(_)) => return unsupported("ORDER BY ... USING"),
            Some(OrderBySort::Desc) => " DESC",
            Some(OrderBySort::Asc) => " ASC",
            None => "",
        };
        let target_sql = match &term.expr {
            Expr::Value(v) => match &v.value {
                SqlValue::Number(s, _) => {
                    let n: usize = s
                        .parse()
                        .map_err(|_| SqlError::Parse(format!("bad ORDER BY ordinal {s}")))?;
                    if n == 0 {
                        return Err(SqlError::Schema("ORDER BY ordinal 0".into()));
                    }
                    if let Some(w) = proj_width {
                        if n > w {
                            return Err(SqlError::Schema(format!(
                                "ORDER BY ordinal {n} out of range (1..={w})"
                            )));
                        }
                    }
                    n.to_string()
                }
                _ => return unsupported("ORDER BY literal"),
            },
            Expr::Identifier(_) | Expr::CompoundIdentifier(_) => render_colref(&term.expr)?,
            other => {
                return unsupported(format!(
                    "ORDER BY expression `{other}` (column refs, aliases, and ordinals only)"
                ))
            }
        };
        parts.push(format!("{target_sql}{dir_sql}"));
    }
    Ok(format!("ORDER BY {}", parts.join(", ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SqlDb;

    #[test]
    fn placeholder_snapshots_across_dialects() {
        let q = "SELECT category, COUNT(DISTINCT city) AS cities, SUM(amount) AS total \
                 FROM events \
                 WHERE status = 'paid' AND category IN (1, 3) AND amount BETWEEN 100 AND 500 \
                 GROUP BY category \
                 ORDER BY total DESC, category ASC \
                 LIMIT 5 OFFSET 2";

        let pg = render_select_query(q, RenderDialect::Postgres).unwrap();
        assert_eq!(
            pg.sql,
            "SELECT \"category\", COUNT(DISTINCT \"city\") AS \"cities\", SUM(\"amount\") AS \"total\" \
             FROM \"events\" \
             WHERE \"status\" = $1 AND \"category\" IN ($2, $3) AND \"amount\" BETWEEN $4 AND $5 \
             GROUP BY \"category\" \
             ORDER BY \"total\" DESC, \"category\" ASC \
             LIMIT $6 OFFSET $7"
        );
        let expected_params = vec![
            Value::Text("paid".into()),
            Value::Num(1.0),
            Value::Num(3.0),
            Value::Num(100.0),
            Value::Num(500.0),
            Value::Num(5.0),
            Value::Num(2.0),
        ];
        assert_eq!(pg.params, expected_params);

        let duck = render_select_query(q, RenderDialect::DuckDb).unwrap();
        let sqlite = render_select_query(q, RenderDialect::Sqlite).unwrap();
        let expected_qmark =
            "SELECT \"category\", COUNT(DISTINCT \"city\") AS \"cities\", SUM(\"amount\") AS \"total\" \
             FROM \"events\" \
             WHERE \"status\" = ?1 AND \"category\" IN (?2, ?3) AND \"amount\" BETWEEN ?4 AND ?5 \
             GROUP BY \"category\" \
             ORDER BY \"total\" DESC, \"category\" ASC \
             LIMIT ?6 OFFSET ?7";
        assert_eq!(duck.sql, expected_qmark);
        assert_eq!(duck.params, expected_params);
        assert_eq!(sqlite.sql, expected_qmark);
        assert_eq!(sqlite.params, expected_params);
    }

    #[test]
    fn ddl_type_mapping_and_identifier_escaping() {
        let mut db = SqlDb::new();
        db.execute(
            "CREATE TABLE \"select\" (\"order\" INTEGER, \"group\" TEXT, \"a\"\"b\" DOUBLE)",
        )
        .unwrap();
        let table = db.table("select").unwrap();

        assert_eq!(
            render_table_ddl(table, RenderDialect::Postgres).unwrap(),
            "CREATE TABLE \"select\" (\"order\" DOUBLE PRECISION, \"group\" TEXT, \"a\"\"b\" DOUBLE PRECISION)"
        );
        assert_eq!(
            render_table_ddl(table, RenderDialect::DuckDb).unwrap(),
            "CREATE TABLE \"select\" (\"order\" DOUBLE, \"group\" TEXT, \"a\"\"b\" DOUBLE)"
        );
        assert_eq!(
            render_table_ddl(table, RenderDialect::Sqlite).unwrap(),
            "CREATE TABLE \"select\" (\"order\" REAL, \"group\" TEXT, \"a\"\"b\" REAL)"
        );

        let mut bad_nul = table.clone();
        bad_nul.name = "users\0drop".into();
        assert!(matches!(
            render_table_ddl(&bad_nul, RenderDialect::Postgres),
            Err(SqlError::Schema(_))
        ));

        let mut bad_col_nul = table.clone();
        bad_col_nul.cols[0].0 = "id\0name".into();
        assert!(matches!(
            render_table_ddl(&bad_col_nul, RenderDialect::Sqlite),
            Err(SqlError::Schema(_))
        ));

        let mut bad_empty = table.clone();
        bad_empty.name = String::new();
        assert!(matches!(
            render_table_ddl(&bad_empty, RenderDialect::DuckDb),
            Err(SqlError::Schema(_))
        ));

        let mut bad_col_empty = table.clone();
        bad_col_empty.cols[0].0 = String::new();
        assert!(matches!(
            render_table_ddl(&bad_col_empty, RenderDialect::Postgres),
            Err(SqlError::Schema(_))
        ));
    }

    #[test]
    fn adversarial_sqli_and_unicode_identifiers() {
        let payload = "'; DROP TABLE users; --";
        let q = "SELECT \"name\" FROM \"users\" WHERE \"name\" = '''; DROP TABLE users; --'";
        let rendered = render_select_query(q, RenderDialect::Postgres).unwrap();
        assert!(!rendered.sql.contains("DROP TABLE"));
        assert!(!rendered.sql.contains(payload));
        assert_eq!(
            rendered.sql,
            "SELECT \"name\" FROM \"users\" WHERE \"name\" = $1"
        );
        assert_eq!(rendered.params, vec![Value::Text(payload.into())]);

        // Embedded single/double quotes, backslashes, control chars.
        let tricky = "SELECT \"a\"\"b\", \"c\\d\" FROM \"tbl'x\" WHERE \"a\"\"b\" = 'it''s \\n \"quoted\" \t\r\n'";
        let r = render_select_query(tricky, RenderDialect::Sqlite).unwrap();
        assert_eq!(
            r.sql,
            "SELECT \"a\"\"b\", \"c\\d\" FROM \"tbl'x\" WHERE \"a\"\"b\" = ?1"
        );
        assert_eq!(
            r.params,
            vec![Value::Text("it's \\n \"quoted\" \t\r\n".into())]
        );

        // NUL in identifier must be rejected.
        let nul_ident = "SELECT \"a\0b\" FROM \"t\"";
        assert!(matches!(
            render_select_query(nul_ident, RenderDialect::Postgres),
            Err(SqlError::Schema(_))
        ));
        let nul_table = "SELECT \"a\" FROM \"t\0x\"";
        assert!(matches!(
            render_select_query(nul_table, RenderDialect::DuckDb),
            Err(SqlError::Schema(_))
        ));
        let nul_alias = "SELECT \"a\" AS \"x\0y\" FROM \"t\"";
        assert!(matches!(
            render_select_query(nul_alias, RenderDialect::Sqlite),
            Err(SqlError::Schema(_))
        ));

        // NUL in string param is kept safely out of SQL inside params.
        let nul_param = "SELECT \"a\" FROM \"t\" WHERE \"a\" = 'hi\0drop'";
        let rp = render_select_query(nul_param, RenderDialect::Postgres).unwrap();
        assert!(!rp.sql.contains('\0'));
        assert!(!rp.sql.contains("drop"));
        assert_eq!(rp.params, vec![Value::Text("hi\0drop".into())]);

        // Unicode identifiers and SQL keyword identifiers.
        let uni = "SELECT DISTINCT \"thành phố\", \"order\" AS \"group\" FROM \"bảng_数据\" \
                   WHERE \"select\" = 'Đà Nẵng' ORDER BY \"group\" ASC";
        let ru = render_select_query(uni, RenderDialect::Postgres).unwrap();
        assert_eq!(
            ru.sql,
            "SELECT DISTINCT \"thành phố\", \"order\" AS \"group\" FROM \"bảng_数据\" \
             WHERE \"select\" = $1 ORDER BY \"group\" ASC"
        );
        assert_eq!(ru.params, vec![Value::Text("Đà Nẵng".into())]);
    }

    #[test]
    fn rejects_unsupported_and_non_select_constructs() {
        let cases = [
            "SELECT a FROM t; DROP TABLE t",
            "CREATE TABLE t (a INT)",
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET a = 1",
            "DELETE FROM t",
            "SELECT a FROM t UNION SELECT a FROM u",
            "SELECT a FROM (SELECT a FROM t) AS sub",
            "SELECT a FROM t WHERE a IN (SELECT a FROM u)",
            "SELECT a FROM t WHERE a = 1 OR b = 2",
            "SELECT a FROM t WHERE NOT a = 1",
            "SELECT a FROM t WHERE a LIKE '%x%'",
            "SELECT a FROM t WHERE a IS NULL",
            "SELECT a FROM t WHERE a NOT IN (1, 2)",
            "SELECT a FROM t WHERE a NOT BETWEEN 1 AND 2",
            "SELECT lower(a) FROM t",
            "SELECT approx_count_distinct(a) FROM t",
            "SELECT a FROM t GROUP BY a HAVING COUNT(*) > 1",
            "WITH c AS (SELECT a FROM t) SELECT a FROM c",
            "SELECT a FROM t LEFT JOIN u ON t.id = u.id",
            "SELECT a FROM t JOIN u ON t.id = u.id JOIN v ON u.id = v.id",
            "SELECT a FROM t JOIN u ON t.id = t.other",
            "SELECT t.* FROM t",
            "SELECT a + 1 FROM t",
            "SELECT 1 FROM t",
            "SELECT COUNT(1) FROM t",
            "SELECT SUM(DISTINCT a) FROM t",
            "SELECT COUNT(*) OVER () FROM t",
            "SELECT a FROM t ORDER BY a NULLS FIRST",
            "SELECT a FROM t LIMIT 5, 10",
            "SELECT a FROM t LIMIT -1",
            "SELECT a FROM t WHERE a = NULL",
            "SELECT a FROM t WHERE a = 1e400",
        ];
        for sql in cases {
            assert!(
                render_select_query(sql, RenderDialect::Postgres).is_err(),
                "expected error for `{sql}`"
            );
        }
    }
}
