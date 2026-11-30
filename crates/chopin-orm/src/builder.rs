//! Chainable SQL `SELECT` query builder.
//!
//! [`QueryBuilder`] produces parameterised `SELECT` statements at runtime.
//! It is typically obtained via `Model::find()`:
//!
//! ```rust,ignore
//! use chopin_orm::builder::{ColumnTrait, Order};
//!
//! let rows = User::find()
//!     .filter(UserColumn::age.gt(18))
//!     .order_by_col(UserColumn::name, Order::Asc)
//!     .limit(10)
//!     .all(&mut pool)?;
//! ```
//!
//! [`Condition`] (aliased as [`Expr`]) can be composed with `.and()` / `.or()`
//! for complex WHERE clauses without raw SQL string interpolation.
//!
//! ## Raw SQL vs. typed methods
//!
//! The `&str` arguments of [`QueryBuilder::join`], [`QueryBuilder::group_by`],
//! [`QueryBuilder::order_by`] and the clause text of [`Condition::new`] are
//! inserted into the statement **verbatim**. Never build them from user input
//! (e.g. a `?sort=` query parameter) — use the typed alternatives
//! ([`QueryBuilder::order_by_col`], [`QueryBuilder::order_by_column`],
//! [`QueryBuilder::group_by_col`], [`QueryBuilder::join_child`],
//! [`QueryBuilder::join_parent`], [`ColumnTrait`]) and pass values as bind
//! parameters instead.
//!
//! ## Placeholders
//!
//! Inside a raw condition, write `{}` for each value (consumed in order), or
//! `$1`, `$2`, … to refer to the condition's *own* values by position. The
//! builder renumbers every placeholder so that any combination of conditions
//! produces consecutive `$n` parameters. Placeholders inside string
//! literals, quoted identifiers, dollar-quoted strings and comments are left
//! untouched.
use crate::sql::{Placeholder, Segment, quote_qualified, quote_table, scan};
use crate::{Model, OrmError, OrmResult, PgValue};
use std::marker::PhantomData;

/// A type alias for `Condition<M>`, representing a SQL expression for a specific Model.
pub type Expr<M> = Condition<M>;

/// A tree representing a SQL condition (WHERE or HAVING clause) used to filter queries.
/// Supports generic `And` and `Or` nesting and binds indexed parameters.
pub enum Condition<M> {
    Raw(String, Vec<PgValue>, PhantomData<M>),
    And(Vec<Condition<M>>),
    Or(Vec<Condition<M>>),
}

impl<M> Clone for Condition<M> {
    fn clone(&self) -> Self {
        match self {
            Condition::Raw(c, p, _) => Condition::Raw(c.clone(), p.clone(), PhantomData),
            Condition::And(c) => Condition::And(c.clone()),
            Condition::Or(c) => Condition::Or(c.clone()),
        }
    }
}

impl<M> std::fmt::Debug for Condition<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Condition::Raw(c, p, _) => f.debug_tuple("Raw").field(c).field(p).finish(),
            Condition::And(c) => f.debug_tuple("And").field(c).finish(),
            Condition::Or(c) => f.debug_tuple("Or").field(c).finish(),
        }
    }
}

impl<M> Condition<M> {
    /// Create a raw SQL condition segment.
    ///
    /// The clause text is inserted **verbatim** (it is raw SQL — never build
    /// it from user input). Pass values through `params` and reference them
    /// with `{}` (one per value, in order) or `$1`, `$2`, … (positions within
    /// this condition's own `params`). Don't mix both styles in one clause.
    ///
    /// ```ignore
    /// Condition::new("age > {}", vec![25.to_sql()])
    /// Condition::new("a = $1 OR b = $1", vec![x.to_sql()])
    /// ```
    pub fn new(clause: impl Into<String>, params: Vec<PgValue>) -> Self {
        Condition::Raw(clause.into(), params, PhantomData)
    }

    /// Combine this condition with another using `AND`.
    pub fn and(self, other: Self) -> Self {
        match self {
            Condition::And(mut conds) => {
                conds.push(other);
                Condition::And(conds)
            }
            _ => Condition::And(vec![self, other]),
        }
    }

    /// Combine this condition with another using `OR`.
    pub fn or(self, other: Self) -> Self {
        match self {
            Condition::Or(mut conds) => {
                conds.push(other);
                Condition::Or(conds)
            }
            _ => Condition::Or(vec![self, other]),
        }
    }

    /// Resolves the condition tree into SQL with globally numbered `$n`
    /// placeholders, appending the referenced values to `params_out`.
    ///
    /// The parameters of a raw condition are numbered after everything
    /// already in `params_out`, so conditions can be combined freely.
    fn resolve<'a>(&'a self, params_out: &mut Vec<&'a PgValue>) -> OrmResult<String> {
        match self {
            Condition::Raw(clause, params, _) => {
                let resolved = renumber(clause, params.len(), params_out.len())?;
                params_out.extend(params.iter());
                Ok(resolved)
            }
            Condition::And(conds) => Self::resolve_group(conds, " AND ", "TRUE", params_out),
            Condition::Or(conds) => Self::resolve_group(conds, " OR ", "FALSE", params_out),
        }
    }

    fn resolve_group<'a>(
        conds: &'a [Condition<M>],
        sep: &str,
        empty: &str,
        params_out: &mut Vec<&'a PgValue>,
    ) -> OrmResult<String> {
        if conds.is_empty() {
            return Ok(empty.to_string());
        }
        let mut parts = Vec::with_capacity(conds.len());
        for c in conds {
            parts.push(c.resolve(params_out)?);
        }
        Ok(format!("({})", parts.join(sep)))
    }
}

/// Rewrites the placeholders of one raw clause owning `n_params` values to
/// global `$n` numbers starting after `base`.
///
/// `{}` placeholders take the clause's values in order. `$k` refers to the
/// clause's k-th value. For backwards compatibility, a clause whose `$k`
/// numbers only make sense as *global* positions (all within
/// `base+1..=base+n_params`) is accepted as such.
fn renumber(clause: &str, n_params: usize, base: usize) -> OrmResult<String> {
    let mut seq = 0usize;
    let mut numbered = Vec::new();
    scan(clause, |seg| match seg {
        Segment::Placeholder(Placeholder::Seq) => seq += 1,
        Segment::Placeholder(Placeholder::Numbered(n)) => numbered.push(n),
        Segment::Text(_) => {}
    });

    let err = |msg: String| {
        Err(OrmError::ModelError(format!(
            "{} in condition `{}`",
            msg, clause
        )))
    };

    if seq > 0 && !numbered.is_empty() {
        return err("cannot mix `{}` and `$n` placeholders".into());
    }
    if seq != 0 && seq != n_params {
        return err(format!(
            "{} `{{}}` placeholder(s) but {} parameter(s)",
            seq, n_params
        ));
    }

    let local_ok = numbered.iter().all(|&n| n >= 1 && n <= n_params);
    let legacy_global =
        !local_ok && base > 0 && numbered.iter().all(|&n| n > base && n - base <= n_params);
    if !local_ok && !legacy_global {
        let bad = numbered
            .iter()
            .find(|&&n| n == 0 || n > n_params)
            .copied()
            .unwrap_or(0);
        return err(format!(
            "placeholder ${} is out of range for {} parameter(s)",
            bad, n_params
        ));
    }
    if seq == 0 {
        let mut referenced = vec![false; n_params];
        for &n in &numbered {
            let local = if legacy_global { n - base } else { n };
            referenced[local - 1] = true;
        }
        if let Some(missing) = referenced.iter().position(|r| !r) {
            return err(format!(
                "parameter {} of {} is never referenced",
                missing + 1,
                n_params
            ));
        }
    }

    let mut out = String::with_capacity(clause.len() + 8);
    let mut next_seq = 0usize;
    scan(clause, |seg| match seg {
        Segment::Text(t) => out.push_str(t),
        Segment::Placeholder(Placeholder::Seq) => {
            next_seq += 1;
            out.push('$');
            out.push_str(&(base + next_seq).to_string());
        }
        Segment::Placeholder(Placeholder::Numbered(n)) => {
            let local = if legacy_global { n - base } else { n };
            out.push('$');
            out.push_str(&(base + local).to_string());
        }
    });
    Ok(out)
}

/// Sort direction for typed `ORDER BY` terms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Order {
    #[default]
    Asc,
    Desc,
}

impl Order {
    fn as_sql(self) -> &'static str {
        match self {
            Order::Asc => "ASC",
            Order::Desc => "DESC",
        }
    }
}

impl std::str::FromStr for Order {
    type Err = OrmError;

    /// Parses `asc` / `desc` (case-insensitive), e.g. from a `?dir=` query parameter.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.eq_ignore_ascii_case("asc") {
            Ok(Order::Asc)
        } else if s.eq_ignore_ascii_case("desc") {
            Ok(Order::Desc)
        } else {
            Err(OrmError::ModelError(format!(
                "invalid sort order `{}` (expected `asc` or `desc`)",
                s
            )))
        }
    }
}

fn column_op<M>(column: String, op: &str, val: PgValue) -> Expr<M> {
    Expr::new(format!("{} {} {{}}", column, op), vec![val])
}

/// Trait for defining operations natively on database columns.
///
/// Implemented by the `<Model>Column` enum generated by `#[derive(Model)]`.
/// Every expression references the column as `"table"."column"` (quoted and
/// qualified, so it stays unambiguous in joins) and passes values as bind
/// parameters.
pub trait ColumnTrait<M: Model> {
    /// The raw (unquoted) column name.
    fn column_name(&self) -> &'static str;

    /// The quoted, table-qualified column reference used in generated SQL.
    fn qualified_name(&self) -> String {
        quote_qualified(M::table_name(), self.column_name())
    }

    fn eq(self, val: impl crate::ToSql) -> Expr<M>
    where
        Self: Sized,
    {
        column_op(self.qualified_name(), "=", val.to_sql())
    }
    fn neq(self, val: impl crate::ToSql) -> Expr<M>
    where
        Self: Sized,
    {
        column_op(self.qualified_name(), "!=", val.to_sql())
    }
    fn gt(self, val: impl crate::ToSql) -> Expr<M>
    where
        Self: Sized,
    {
        column_op(self.qualified_name(), ">", val.to_sql())
    }
    fn gte(self, val: impl crate::ToSql) -> Expr<M>
    where
        Self: Sized,
    {
        column_op(self.qualified_name(), ">=", val.to_sql())
    }
    fn lt(self, val: impl crate::ToSql) -> Expr<M>
    where
        Self: Sized,
    {
        column_op(self.qualified_name(), "<", val.to_sql())
    }
    fn lte(self, val: impl crate::ToSql) -> Expr<M>
    where
        Self: Sized,
    {
        column_op(self.qualified_name(), "<=", val.to_sql())
    }
    #[allow(clippy::wrong_self_convention)]
    fn is_null(self) -> Expr<M>
    where
        Self: Sized,
    {
        Expr::new(format!("{} IS NULL", self.qualified_name()), vec![])
    }
    #[allow(clippy::wrong_self_convention)]
    fn is_not_null(self) -> Expr<M>
    where
        Self: Sized,
    {
        Expr::new(format!("{} IS NOT NULL", self.qualified_name()), vec![])
    }
    fn count(self) -> Expr<M>
    where
        Self: Sized,
    {
        Expr::new(format!("COUNT({})", self.qualified_name()), vec![])
    }
    fn sum(self) -> Expr<M>
    where
        Self: Sized,
    {
        Expr::new(format!("SUM({})", self.qualified_name()), vec![])
    }
    fn max(self) -> Expr<M>
    where
        Self: Sized,
    {
        Expr::new(format!("MAX({})", self.qualified_name()), vec![])
    }
    fn min(self) -> Expr<M>
    where
        Self: Sized,
    {
        Expr::new(format!("MIN({})", self.qualified_name()), vec![])
    }
    /// `column LIKE pattern`. The value is a pattern: `%` and `_` are
    /// wildcards. Escape user input with [`crate::escape_like`], or use
    /// [`ColumnTrait::contains`] / [`ColumnTrait::starts_with`] /
    /// [`ColumnTrait::ends_with`].
    fn like(self, val: impl crate::ToSql) -> Expr<M>
    where
        Self: Sized,
    {
        column_op(self.qualified_name(), "LIKE", val.to_sql())
    }
    /// Case-insensitive [`ColumnTrait::like`].
    fn ilike(self, val: impl crate::ToSql) -> Expr<M>
    where
        Self: Sized,
    {
        column_op(self.qualified_name(), "ILIKE", val.to_sql())
    }
    /// `column LIKE '%text%'` with `text` matched literally (wildcards escaped).
    fn contains(self, text: &str) -> Expr<M>
    where
        Self: Sized,
    {
        let pattern = format!("%{}%", crate::sql::escape_like(text));
        column_op(self.qualified_name(), "LIKE", PgValue::Text(pattern))
    }
    /// `column LIKE 'text%'` with `text` matched literally (wildcards escaped).
    fn starts_with(self, text: &str) -> Expr<M>
    where
        Self: Sized,
    {
        let pattern = format!("{}%", crate::sql::escape_like(text));
        column_op(self.qualified_name(), "LIKE", PgValue::Text(pattern))
    }
    /// `column LIKE '%text'` with `text` matched literally (wildcards escaped).
    fn ends_with(self, text: &str) -> Expr<M>
    where
        Self: Sized,
    {
        let pattern = format!("%{}", crate::sql::escape_like(text));
        column_op(self.qualified_name(), "LIKE", PgValue::Text(pattern))
    }
    /// `column IN (...)`. An empty list yields `FALSE` (matches nothing).
    #[allow(clippy::wrong_self_convention)]
    fn is_in<T: crate::ToSql>(self, vals: Vec<T>) -> Expr<M>
    where
        Self: Sized,
    {
        if vals.is_empty() {
            return Expr::new("FALSE", vec![]);
        }
        let placeholders = vec!["{}"; vals.len()].join(", ");
        let params: Vec<PgValue> = vals.into_iter().map(|v| v.to_sql()).collect();
        Expr::new(
            format!("{} IN ({})", self.qualified_name(), placeholders),
            params,
        )
    }
    /// `column NOT IN (...)`. An empty list yields `TRUE` (matches everything).
    fn not_in<T: crate::ToSql>(self, vals: Vec<T>) -> Expr<M>
    where
        Self: Sized,
    {
        if vals.is_empty() {
            return Expr::new("TRUE", vec![]);
        }
        let placeholders = vec!["{}"; vals.len()].join(", ");
        let params: Vec<PgValue> = vals.into_iter().map(|v| v.to_sql()).collect();
        Expr::new(
            format!("{} NOT IN ({})", self.qualified_name(), placeholders),
            params,
        )
    }
}

/// A type-safe SQL query builder.
///
/// Constructed primarily via `<Model>::find()`.
/// Chain methods like `.filter()`, `.order_by_col()`, and `.limit()` before executing.
#[must_use = "QueryBuilder does nothing until executed with .all(), .one(), .count(), etc."]
pub struct QueryBuilder<M> {
    _marker: PhantomData<M>,
    select_override: Option<Vec<Expr<M>>>,
    joins: Vec<String>,
    filters: Vec<Expr<M>>,
    group_by: Vec<String>,
    having: Vec<Expr<M>>,
    order_by: Vec<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

impl<M> Clone for QueryBuilder<M> {
    fn clone(&self) -> Self {
        Self {
            _marker: PhantomData,
            select_override: self.select_override.clone(),
            joins: self.joins.clone(),
            filters: self.filters.clone(),
            group_by: self.group_by.clone(),
            having: self.having.clone(),
            order_by: self.order_by.clone(),
            limit: self.limit,
            offset: self.offset,
        }
    }
}

impl<M: Model + Send + Sync> Default for QueryBuilder<M> {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BuildMode {
    /// The full SELECT statement.
    Select,
    /// `SELECT COUNT(*) FROM (<query without ORDER BY/LIMIT/OFFSET>) AS t`.
    Count,
}

/// Postgres `LIMIT`/`OFFSET` are `bigint`.
fn check_bigint(what: &str, v: usize) -> OrmResult<()> {
    if v as u64 > i64::MAX as u64 {
        return Err(OrmError::ModelError(format!(
            "{} {} exceeds the maximum PostgreSQL bigint",
            what, v
        )));
    }
    Ok(())
}

impl<M: Model + Send + Sync> QueryBuilder<M> {
    pub fn new() -> Self {
        Self {
            _marker: PhantomData,
            select_override: None,
            joins: Vec::new(),
            filters: Vec::new(),
            group_by: Vec::new(),
            having: Vec::new(),
            order_by: Vec::new(),
            limit: None,
            offset: None,
        }
    }

    /// Add a WHERE filter clause (multiple filters are AND-ed).
    ///
    /// Accepts a typed expression (`UserColumn::age.gte(18)`), a
    /// [`Condition`], or a raw `(clause, params)` tuple whose clause uses `{}`
    /// or `$1..$n` placeholders local to that tuple (see the
    /// [module docs](self)).
    pub fn filter<E>(mut self, expr: E) -> Self
    where
        E: IntoExpr<M>,
    {
        self.filters.push(expr.into_expr());
        self
    }

    /// Replaces the select list (e.g. with aggregates). Use with
    /// [`QueryBuilder::into_raw`] when the result no longer maps to `M`.
    pub fn select_only<E: IntoExpr<M>>(mut self, exprs: Vec<E>) -> Self {
        self.select_override = Some(exprs.into_iter().map(|e| e.into_expr()).collect());
        self
    }

    /// Appends a **raw SQL** join clause, e.g.
    /// `"JOIN authors ON authors.id = posts.author_id"`.
    ///
    /// The text is inserted verbatim — never build it from user input.
    /// Prefer [`QueryBuilder::join_child`] / [`QueryBuilder::join_parent`].
    pub fn join(mut self, clause: &str) -> Self {
        self.joins.push(clause.into());
        self
    }

    /// Adds an `INNER JOIN` to child model `R` (which `belongs_to` `M`),
    /// resolving the foreign key from `HasForeignKey`.
    ///
    /// While a join is present the default select list is qualified with
    /// `M`'s table, so the result still maps to `M`.
    pub fn join_child<R: Model + crate::HasForeignKey<M>>(mut self) -> Self {
        let (other_table, mappings) = R::foreign_key_info();
        let my_table = M::table_name();

        let join_on = mappings
            .iter()
            .map(|(child_col, parent_col)| {
                format!(
                    "{} = {}",
                    quote_qualified(other_table, child_col),
                    quote_qualified(my_table, parent_col)
                )
            })
            .collect::<Vec<_>>()
            .join(" AND ");

        self.joins
            .push(format!("JOIN {} ON {}", quote_table(other_table), join_on));
        self
    }

    /// Adds an `INNER JOIN` to parent model `R` (which `M` `belongs_to`).
    pub fn join_parent<R: Model>(mut self) -> Self
    where
        M: crate::HasForeignKey<R>,
    {
        let (my_table, mappings) = M::foreign_key_info();
        let other_table = R::table_name();

        let join_on = mappings
            .iter()
            .map(|(local_col, parent_col)| {
                format!(
                    "{} = {}",
                    quote_qualified(other_table, parent_col),
                    quote_qualified(my_table, local_col)
                )
            })
            .collect::<Vec<_>>()
            .join(" AND ");

        self.joins
            .push(format!("JOIN {} ON {}", quote_table(other_table), join_on));
        self
    }

    /// Sets a **raw SQL** `GROUP BY` clause, replacing any previous grouping.
    ///
    /// The text is inserted verbatim — never build it from user input.
    /// Prefer [`QueryBuilder::group_by_col`].
    pub fn group_by(mut self, clause: &str) -> Self {
        self.group_by = vec![clause.to_string()];
        self
    }

    /// Appends a typed column to the `GROUP BY` clause.
    pub fn group_by_col<C: ColumnTrait<M>>(mut self, column: C) -> Self {
        self.group_by.push(column.qualified_name());
        self
    }

    pub fn having<E: IntoExpr<M>>(mut self, expr: E) -> Self {
        self.having.push(expr.into_expr());
        self
    }

    /// Sets a **raw SQL** `ORDER BY` clause (e.g. `"name DESC"`), replacing
    /// any previous ordering.
    ///
    /// The text is inserted verbatim. **Never pass user input** such as a
    /// `?sort=` parameter — that is SQL injection. Use
    /// [`QueryBuilder::order_by_col`] or [`QueryBuilder::order_by_column`]
    /// instead.
    pub fn order_by(mut self, clause: &str) -> Self {
        self.order_by = vec![clause.to_string()];
        self
    }

    /// Appends a typed `ORDER BY` term: `"table"."column" ASC|DESC`.
    pub fn order_by_col<C: ColumnTrait<M>>(mut self, column: C, order: Order) -> Self {
        self.order_by
            .push(format!("{} {}", column.qualified_name(), order.as_sql()));
        self
    }

    /// Appends an `ORDER BY` term for a column given by name — safe for user
    /// input such as `?sort=name&dir=desc`.
    ///
    /// Returns an error unless `column` is one of `M`'s columns, so arbitrary
    /// SQL can never reach the statement.
    pub fn order_by_column(mut self, column: &str, order: Order) -> OrmResult<Self> {
        if !M::columns().contains(&column) {
            return Err(OrmError::ModelError(format!(
                "cannot order by unknown column `{}` of table `{}`",
                column,
                M::table_name()
            )));
        }
        self.order_by.push(format!(
            "{} {}",
            quote_qualified(M::table_name(), column),
            order.as_sql()
        ));
        Ok(self)
    }

    pub fn limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    pub fn offset(mut self, offset: usize) -> Self {
        self.offset = Some(offset);
        self
    }

    fn default_select_list(&self) -> String {
        if self.joins.is_empty() {
            M::select_clause().to_string()
        } else {
            // Qualify every column so joined tables with overlapping column
            // names (e.g. `id`) don't make the reference ambiguous.
            let table = M::table_name();
            M::columns()
                .iter()
                .map(|c| quote_qualified(table, c))
                .collect::<Vec<_>>()
                .join(", ")
        }
    }

    fn build(&self, mode: BuildMode) -> OrmResult<(String, Vec<&PgValue>)> {
        let mut params: Vec<&PgValue> = Vec::new();

        let select_list = match &self.select_override {
            Some(exprs) => {
                let mut parts = Vec::with_capacity(exprs.len());
                for e in exprs {
                    parts.push(e.resolve(&mut params)?);
                }
                parts.join(", ")
            }
            None if mode == BuildMode::Count => "1".to_string(),
            None => self.default_select_list(),
        };

        let mut query = format!(
            "SELECT {} FROM {}",
            select_list,
            quote_table(M::table_name())
        );

        if !self.joins.is_empty() {
            query.push(' ');
            query.push_str(&self.joins.join(" "));
        }

        if !self.filters.is_empty() {
            let mut parts = Vec::with_capacity(self.filters.len());
            for f in &self.filters {
                parts.push(f.resolve(&mut params)?);
            }
            query.push_str(" WHERE ");
            query.push_str(&parts.join(" AND "));
        }

        if !self.group_by.is_empty() {
            query.push_str(" GROUP BY ");
            query.push_str(&self.group_by.join(", "));
        }

        if !self.having.is_empty() {
            let mut parts = Vec::with_capacity(self.having.len());
            for h in &self.having {
                parts.push(h.resolve(&mut params)?);
            }
            query.push_str(" HAVING ");
            query.push_str(&parts.join(" AND "));
        }

        if mode == BuildMode::Count {
            return Ok((
                format!("SELECT COUNT(*) FROM ({}) AS \"chopin_count\"", query),
                params,
            ));
        }

        if !self.order_by.is_empty() {
            query.push_str(" ORDER BY ");
            query.push_str(&self.order_by.join(", "));
        }

        if let Some(limit) = self.limit {
            check_bigint("LIMIT", limit)?;
            query.push_str(&format!(" LIMIT {}", limit));
        }

        if let Some(offset) = self.offset {
            check_bigint("OFFSET", offset)?;
            query.push_str(&format!(" OFFSET {}", offset));
        }

        Ok((query, params))
    }

    pub(crate) fn build_query(&self) -> OrmResult<(String, Vec<&PgValue>)> {
        self.build(BuildMode::Select)
    }

    /// Returns the SQL and bind parameters this builder would execute,
    /// without running it. Useful for logging and tests.
    pub fn build_sql(&self) -> OrmResult<(String, Vec<PgValue>)> {
        let (sql, params) = self.build_query()?;
        Ok((sql, params.into_iter().cloned().collect()))
    }

    fn run(
        executor: &mut impl crate::Executor,
        query: &str,
        params: &[&PgValue],
    ) -> OrmResult<Vec<crate::Row>> {
        crate::sql::verify_placeholders(query, params.len())?;
        #[cfg(feature = "log")]
        log::debug!("query: {} | params: {}", query, params.len());
        let params_ref: Vec<&dyn chopin_pg::types::ToSql> =
            params.iter().map(|p| *p as _).collect();
        executor.query(query, &params_ref)
    }

    /// Executes the query and returns raw `Row` results without model mapping.
    pub fn into_raw(self, executor: &mut impl crate::Executor) -> OrmResult<Vec<crate::Row>> {
        let (query, params) = self.build_query()?;
        Self::run(executor, &query, &params)
    }

    /// Executes the query and returns a list of models.
    pub fn all(self, executor: &mut impl crate::Executor) -> OrmResult<Vec<M>> {
        let (query, params) = self.build_query()?;
        let rows = Self::run(executor, &query, &params)?;

        let mut result = Vec::with_capacity(rows.len());
        for row in rows {
            result.push(M::from_row(&row)?);
        }
        Ok(result)
    }

    /// Converts this query builder into a `Paginator` using the specified page size.
    ///
    /// A `page_size` of zero is rejected when the page is fetched.
    pub fn paginate(self, page_size: usize) -> Paginator<M> {
        Paginator::new(self, page_size)
    }

    /// Executes the query, returning the first matching model, or `None` if not found.
    pub fn one(mut self, executor: &mut impl crate::Executor) -> OrmResult<Option<M>> {
        self.limit = Some(1);
        let mut all = self.all(executor)?;
        Ok(all.pop())
    }

    /// Counts the rows this query returns, ignoring `ORDER BY`, `LIMIT` and
    /// `OFFSET`.
    ///
    /// Runs `SELECT COUNT(*) FROM (<query>) AS t`, so filters, joins,
    /// `GROUP BY` (one row per group) and `HAVING` are all respected.
    pub fn count(self, executor: &mut impl crate::Executor) -> OrmResult<i64> {
        let (query, params) = self.build(BuildMode::Count)?;
        let rows = Self::run(executor, &query, &params)?;
        let row = rows
            .first()
            .ok_or_else(|| OrmError::Extraction("COUNT(*) returned no rows".into()))?;
        match row.get(0).map_err(OrmError::from)? {
            PgValue::Int8(v) => Ok(v),
            PgValue::Int4(v) => Ok(v as i64),
            PgValue::Int2(v) => Ok(v as i64),
            PgValue::Text(s) => s
                .parse()
                .map_err(|_| OrmError::Extraction(format!("invalid COUNT(*) value `{}`", s))),
            other => Err(OrmError::Extraction(format!(
                "unexpected COUNT(*) value {:?}",
                other
            ))),
        }
    }
}

/// A paginated result set holding data and metadata (counts).
#[derive(Debug)]
pub struct Page<M> {
    pub items: Vec<M>,
    pub total: i64,
    pub page: usize,
    pub page_size: usize,
    pub total_pages: usize,
}

impl<M> Page<M> {
    /// Returns `true` if there are more pages after this one.
    pub fn has_next(&self) -> bool {
        self.page < self.total_pages
    }

    /// Returns `true` if there are pages before this one.
    pub fn has_prev(&self) -> bool {
        self.page > 1
    }
}

/// An iterator-like coordinator wrapping a `QueryBuilder` for pagination slicing.
#[must_use = "Paginator does nothing until .fetch() is called"]
pub struct Paginator<M> {
    builder: QueryBuilder<M>,
    page_size: usize,
    page: usize,
}

impl<M: Model + Send + Sync> Paginator<M> {
    pub fn new(builder: QueryBuilder<M>, page_size: usize) -> Self {
        Self {
            builder,
            page_size,
            page: 1,
        }
    }

    /// Selects the page to fetch (1-indexed; `0` is treated as `1`).
    pub fn page(mut self, page: usize) -> Self {
        self.page = page;
        self
    }

    /// Executes the underlying count and slice queries, returning a populated `Page`.
    ///
    /// Errors if `page_size` is zero or if `page`/`page_size` would overflow
    /// the row offset.
    pub fn fetch(self, executor: &mut impl crate::Executor) -> OrmResult<Page<M>> {
        if self.page_size == 0 {
            return Err(OrmError::ModelError(
                "page_size must be greater than zero".into(),
            ));
        }
        let page = self.page.max(1);
        let offset = (page - 1).checked_mul(self.page_size).ok_or_else(|| {
            OrmError::ModelError(format!(
                "page {} with page_size {} overflows the row offset",
                page, self.page_size
            ))
        })?;
        check_bigint("page_size", self.page_size)?;
        check_bigint("offset", offset)?;

        let total = self.builder.clone().count(executor)?;

        let items = self
            .builder
            .limit(self.page_size)
            .offset(offset)
            .all(executor)?;

        let total_pages = (total.max(0) as u64).div_ceil(self.page_size as u64) as usize;

        Ok(Page {
            items,
            total,
            page,
            page_size: self.page_size,
            total_pages,
        })
    }
}

pub trait IntoExpr<M> {
    fn into_expr(self) -> Expr<M>;
}

impl<M> IntoExpr<M> for Expr<M> {
    fn into_expr(self) -> Expr<M> {
        self
    }
}

/// Raw `(clause, params)` filters, e.g. `("age > $1", vec![18.to_sql()])`.
/// `$n` refers to the n-th value of *this* tuple; the builder renumbers it.
impl<M, S: Into<String>> IntoExpr<M> for (S, Vec<PgValue>) {
    fn into_expr(self) -> Expr<M> {
        Expr::new(self.0.into(), self.1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::MockExecutor;
    use crate::{FromRow, Model, ToSql};
    use chopin_pg::Row;

    struct MockModel {
        pub id: i32,
    }

    impl crate::Validate for MockModel {}

    impl FromRow for MockModel {
        fn from_row(_row: &Row) -> OrmResult<Self> {
            Ok(Self { id: 0 })
        }
    }

    impl Model for MockModel {
        fn table_name() -> &'static str {
            "mocks"
        }
        fn primary_key_columns() -> &'static [&'static str] {
            &["id"]
        }
        fn generated_columns() -> &'static [&'static str] {
            &["id"]
        }
        fn columns() -> &'static [&'static str] {
            &["id", "name"]
        }
        fn select_clause() -> &'static str {
            "\"id\", \"name\""
        }
        fn primary_key_values(&self) -> Vec<PgValue> {
            vec![PgValue::Int4(self.id)]
        }
        fn set_generated_values(&mut self, mut vals: Vec<PgValue>) -> OrmResult<()> {
            if vals.is_empty() {
                return Ok(());
            }
            if let PgValue::Int4(v) = vals.remove(0) {
                self.id = v;
            }
            Ok(())
        }
        fn get_values(&self) -> Vec<PgValue> {
            vec![]
        }
        fn create_table_stmt() -> String {
            "".into()
        }
        fn column_definitions() -> Vec<(&'static str, &'static str)> {
            vec![]
        }
    }

    #[derive(Clone, Copy)]
    enum MockColumn {
        Id,
        Name,
    }

    impl ColumnTrait<MockModel> for MockColumn {
        fn column_name(&self) -> &'static str {
            match self {
                Self::Id => "id",
                Self::Name => "name",
            }
        }
    }

    fn sql(qb: &QueryBuilder<MockModel>) -> String {
        qb.build_query().unwrap().0
    }

    fn sql_and_params(qb: &QueryBuilder<MockModel>) -> (String, Vec<PgValue>) {
        qb.build_sql().unwrap()
    }

    #[test]
    fn test_query_builder_sql_generation() {
        let qb: QueryBuilder<MockModel> = QueryBuilder::new();
        assert_eq!(sql(&qb), "SELECT \"id\", \"name\" FROM \"mocks\"");

        let qb = QueryBuilder::<MockModel>::new()
            .filter(("name = $1", vec![1.to_sql()]))
            .filter(("id > $1", vec![2.to_sql()]));
        assert_eq!(
            sql(&qb),
            "SELECT \"id\", \"name\" FROM \"mocks\" WHERE name = $1 AND id > $2"
        );

        let qb = QueryBuilder::<MockModel>::new()
            .order_by("name DESC")
            .limit(10)
            .offset(5);
        assert_eq!(
            sql(&qb),
            "SELECT \"id\", \"name\" FROM \"mocks\" ORDER BY name DESC LIMIT 10 OFFSET 5"
        );
    }

    #[test]
    fn test_limit_and_offset() {
        let qb = QueryBuilder::<MockModel>::new().limit(20);
        assert_eq!(sql(&qb), "SELECT \"id\", \"name\" FROM \"mocks\" LIMIT 20");
        let qb = QueryBuilder::<MockModel>::new().offset(15);
        assert_eq!(sql(&qb), "SELECT \"id\", \"name\" FROM \"mocks\" OFFSET 15");
        let qb = QueryBuilder::<MockModel>::new().limit(5).offset(10);
        assert_eq!(
            sql(&qb),
            "SELECT \"id\", \"name\" FROM \"mocks\" LIMIT 5 OFFSET 10"
        );
    }

    #[test]
    fn test_default_equals_new() {
        let qb_default: QueryBuilder<MockModel> = Default::default();
        let qb_new: QueryBuilder<MockModel> = QueryBuilder::new();
        assert_eq!(sql(&qb_default), sql(&qb_new));
    }

    #[test]
    fn test_dsl_generation_is_quoted_and_qualified() {
        let qb = QueryBuilder::<MockModel>::new()
            .filter(MockColumn::Id.gt(10))
            .filter(MockColumn::Name.eq("test"));
        let (s, params) = sql_and_params(&qb);
        assert_eq!(
            s,
            "SELECT \"id\", \"name\" FROM \"mocks\" WHERE \"mocks\".\"id\" > $1 AND \"mocks\".\"name\" = $2"
        );
        assert_eq!(
            params,
            vec![PgValue::Int4(10), PgValue::Text("test".into())]
        );
    }

    // ─── Placeholder numbering ───────────────────────────────────────────

    #[test]
    fn test_tuple_filter_renumbered_after_dsl() {
        let qb = QueryBuilder::<MockModel>::new()
            .filter(MockColumn::Name.eq("a"))
            .filter(("id = $1", vec![5.to_sql()]));
        let (s, params) = sql_and_params(&qb);
        assert!(
            s.ends_with("WHERE \"mocks\".\"name\" = $1 AND id = $2"),
            "{s}"
        );
        assert_eq!(params, vec![PgValue::Text("a".into()), PgValue::Int4(5)]);
    }

    #[test]
    fn test_legacy_global_numbering_still_accepted() {
        let qb = QueryBuilder::<MockModel>::new()
            .filter(("a = $1", vec![1.to_sql()]))
            .filter(("b = $2 OR c = $3", vec![2.to_sql(), 3.to_sql()]));
        assert!(sql(&qb).ends_with("WHERE a = $1 AND b = $2 OR c = $3"));
    }

    #[test]
    fn test_local_numbering_reuse_and_reorder() {
        let qb = QueryBuilder::<MockModel>::new()
            .filter(MockColumn::Id.eq(1))
            .filter(("b = $2 OR c = $1 OR d = $2", vec![10.to_sql(), 20.to_sql()]));
        let (s, params) = sql_and_params(&qb);
        assert!(s.ends_with("AND b = $3 OR c = $2 OR d = $3"), "{s}");
        assert_eq!(params.len(), 3);
    }

    #[test]
    fn test_nested_conditions_numbering() {
        let cond = MockColumn::Id.eq(1).and(
            MockColumn::Name
                .eq("x")
                .or(Condition::new("id = $1", vec![7.to_sql()])),
        );
        let qb = QueryBuilder::<MockModel>::new()
            .filter(("name <> {}", vec!["z".to_sql()]))
            .filter(cond);
        let (s, params) = sql_and_params(&qb);
        assert!(
            s.ends_with(
                "WHERE name <> $1 AND (\"mocks\".\"id\" = $2 AND (\"mocks\".\"name\" = $3 OR id = $4))"
            ),
            "{s}"
        );
        assert_eq!(params.len(), 4);
    }

    #[test]
    fn test_placeholders_in_literals_untouched() {
        let qb = QueryBuilder::<MockModel>::new().filter((
            "tags = '{}' AND note = 'it''s $1' AND id = {}",
            vec![1.to_sql()],
        ));
        assert!(
            sql(&qb).ends_with("WHERE tags = '{}' AND note = 'it''s $1' AND id = $1"),
            "{}",
            sql(&qb)
        );
    }

    #[test]
    fn test_select_and_having_params_are_numbered_in_order() {
        let qb = QueryBuilder::<MockModel>::new()
            .select_only(vec![Condition::new(
                "COALESCE(name, {})",
                vec!["?".to_sql()],
            )])
            .filter(MockColumn::Id.gt(1))
            .group_by("name")
            .having(("COUNT(*) > {}", vec![2i64.to_sql()]));
        let (s, params) = sql_and_params(&qb);
        assert_eq!(
            s,
            "SELECT COALESCE(name, $1) FROM \"mocks\" WHERE \"mocks\".\"id\" > $2 GROUP BY name HAVING COUNT(*) > $3"
        );
        assert_eq!(params.len(), 3);
    }

    #[test]
    fn test_placeholder_mismatch_is_an_error() {
        // more placeholders than params
        let qb = QueryBuilder::<MockModel>::new().filter(("a = {} AND b = {}", vec![1.to_sql()]));
        assert!(qb.build_query().is_err());
        // param never referenced
        let qb = QueryBuilder::<MockModel>::new().filter(("a = 1", vec![1.to_sql()]));
        assert!(qb.build_query().is_err());
        // out of range
        let qb = QueryBuilder::<MockModel>::new().filter(("a = $2", vec![1.to_sql()]));
        assert!(qb.build_query().is_err());
        // mixing styles
        let qb = QueryBuilder::<MockModel>::new().filter(("a = {} AND b = $1", vec![1.to_sql()]));
        assert!(qb.build_query().is_err());
        // a placeholder in raw join text is caught before execution
        let mut mock = MockExecutor::new();
        let err = QueryBuilder::<MockModel>::new()
            .join("JOIN x ON x.id = $1")
            .all(&mut mock);
        assert!(err.is_err());
        assert!(mock.executed_queries.is_empty());
    }

    #[test]
    fn test_empty_in_lists() {
        let qb = QueryBuilder::<MockModel>::new().filter(MockColumn::Id.is_in(Vec::<i32>::new()));
        assert!(sql(&qb).ends_with("WHERE FALSE"));
        let qb = QueryBuilder::<MockModel>::new().filter(MockColumn::Id.not_in(Vec::<i32>::new()));
        assert!(sql(&qb).ends_with("WHERE TRUE"));
        let qb = QueryBuilder::<MockModel>::new()
            .filter(MockColumn::Id.is_in(vec![1, 2]))
            .filter(MockColumn::Id.not_in(vec![3]));
        let (s, params) = sql_and_params(&qb);
        assert!(
            s.ends_with("WHERE \"mocks\".\"id\" IN ($1, $2) AND \"mocks\".\"id\" NOT IN ($3)"),
            "{s}"
        );
        assert_eq!(params.len(), 3);
    }

    #[test]
    fn test_empty_and_or_groups() {
        let qb = QueryBuilder::<MockModel>::new()
            .filter(Condition::And(vec![]))
            .filter(Condition::Or(vec![]));
        assert!(sql(&qb).ends_with("WHERE TRUE AND FALSE"));
    }

    #[test]
    fn test_like_helpers_escape_wildcards() {
        let qb = QueryBuilder::<MockModel>::new()
            .filter(MockColumn::Name.contains("50%_off"))
            .filter(MockColumn::Name.starts_with("a"))
            .filter(MockColumn::Name.ends_with("z"));
        let (s, params) = sql_and_params(&qb);
        assert!(s.contains("\"mocks\".\"name\" LIKE $1"));
        assert_eq!(
            params,
            vec![
                PgValue::Text("%50\\%\\_off%".into()),
                PgValue::Text("a%".into()),
                PgValue::Text("%z".into()),
            ]
        );
    }

    // ─── Typed ordering / grouping ───────────────────────────────────────

    #[test]
    fn test_typed_order_and_group() {
        let qb = QueryBuilder::<MockModel>::new()
            .group_by_col(MockColumn::Name)
            .order_by_col(MockColumn::Name, Order::Desc)
            .order_by_col(MockColumn::Id, Order::Asc);
        assert_eq!(
            sql(&qb),
            "SELECT \"id\", \"name\" FROM \"mocks\" GROUP BY \"mocks\".\"name\" ORDER BY \"mocks\".\"name\" DESC, \"mocks\".\"id\" ASC"
        );
    }

    #[test]
    fn test_order_by_column_whitelists_names() {
        let qb = QueryBuilder::<MockModel>::new()
            .order_by_column("name", "DESC".parse().unwrap())
            .unwrap();
        assert!(sql(&qb).ends_with("ORDER BY \"mocks\".\"name\" DESC"));
        assert!(
            QueryBuilder::<MockModel>::new()
                .order_by_column("name; DROP TABLE mocks", Order::Asc)
                .is_err()
        );
        assert!("sideways".parse::<Order>().is_err());
    }

    // ─── Count & pagination ──────────────────────────────────────────────

    #[test]
    fn test_count_wraps_query_without_order_limit_offset() {
        let mut mock = MockExecutor::new();
        mock.push_result(vec![crate::mock_row!("count" => 3i64)]);
        let n = QueryBuilder::<MockModel>::new()
            .filter(MockColumn::Id.gt(1))
            .order_by("name")
            .limit(10)
            .offset(20)
            .count(&mut mock)
            .unwrap();
        assert_eq!(n, 3);
        assert_eq!(
            mock.executed_queries[0].0,
            "SELECT COUNT(*) FROM (SELECT 1 FROM \"mocks\" WHERE \"mocks\".\"id\" > $1) AS \"chopin_count\""
        );
        assert_eq!(mock.executed_params[0], vec![PgValue::Int4(1)]);
    }

    #[test]
    fn test_count_keeps_group_by_inside_subquery() {
        let mut mock = MockExecutor::new();
        mock.push_result(vec![crate::mock_row!("count" => 2i64)]);
        QueryBuilder::<MockModel>::new()
            .group_by_col(MockColumn::Name)
            .having(("COUNT(*) > {}", vec![1i64.to_sql()]))
            .count(&mut mock)
            .unwrap();
        assert_eq!(
            mock.executed_queries[0].0,
            "SELECT COUNT(*) FROM (SELECT 1 FROM \"mocks\" GROUP BY \"mocks\".\"name\" HAVING COUNT(*) > $1) AS \"chopin_count\""
        );
    }

    #[test]
    fn test_paginate_rejects_zero_page_size_and_overflow() {
        let mut mock = MockExecutor::new();
        assert!(
            QueryBuilder::<MockModel>::new()
                .paginate(0)
                .fetch(&mut mock)
                .is_err()
        );
        assert!(
            QueryBuilder::<MockModel>::new()
                .paginate(usize::MAX / 2)
                .page(4)
                .fetch(&mut mock)
                .is_err()
        );
        assert!(mock.executed_queries.is_empty());
    }

    #[test]
    fn test_paginate_computes_offset_and_pages() {
        let mut mock = MockExecutor::new();
        mock.push_result(vec![crate::mock_row!("count" => 25i64)]);
        mock.push_result(vec![]);
        let page = QueryBuilder::<MockModel>::new()
            .order_by_col(MockColumn::Name, Order::Asc)
            .paginate(10)
            .page(3)
            .fetch(&mut mock)
            .unwrap();
        assert_eq!(page.total, 25);
        assert_eq!(page.total_pages, 3);
        assert_eq!(page.page, 3);
        assert!(!page.has_next());
        assert!(page.has_prev());
        assert!(
            mock.executed_queries[1]
                .0
                .ends_with("ORDER BY \"mocks\".\"name\" ASC LIMIT 10 OFFSET 20")
        );

        // page 0 is treated as page 1
        let mut mock = MockExecutor::new();
        mock.push_result(vec![crate::mock_row!("count" => 0i64)]);
        let page = QueryBuilder::<MockModel>::new()
            .paginate(10)
            .page(0)
            .fetch(&mut mock)
            .unwrap();
        assert_eq!(page.page, 1);
        assert_eq!(page.total_pages, 0);
        assert!(mock.executed_queries[1].0.ends_with("LIMIT 10 OFFSET 0"));
    }

    #[test]
    fn test_joined_select_list_is_qualified() {
        let qb = QueryBuilder::<MockModel>::new().join("JOIN other ON other.mock_id = mocks.id");
        assert_eq!(
            sql(&qb),
            "SELECT \"mocks\".\"id\", \"mocks\".\"name\" FROM \"mocks\" JOIN other ON other.mock_id = mocks.id"
        );
    }
}
