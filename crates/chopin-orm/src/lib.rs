//! # chopin-orm
//!
//! A type-safe ORM for the Chopin framework, backed by the high-performance
//! `chopin-pg` synchronous PostgreSQL driver.
//!
//! ## Quick Start
//!
//! ```rust,ignore
//! use chopin_orm::{Model, OrmResult, Validate};
//! use chopin_orm::builder::{ColumnTrait, Order};
//!
//! #[derive(Debug, Model)]
//! #[model(table_name = "users")]
//! struct User {
//!     #[model(primary_key)]
//!     id: i32,
//!     name: String,
//!     active: bool,
//! }
//! impl Validate for User {}
//!
//! fn list_active(pool: &mut chopin_orm::PgPool) -> OrmResult<Vec<User>> {
//!     User::find()
//!         .filter(UserColumn::active.eq(true))
//!         .order_by_col(UserColumn::name, Order::Asc)
//!         .limit(20)
//!         .all(pool)
//! }
//! ```
//!
//! ## Key types
//!
//! | Type | Purpose |
//! |---|---|
//! | [`Model`] derive macro | Code-generate CRUD, a `<Model>Column` enum and `find()` |
//! | [`QueryBuilder`] | Chainable `SELECT` builder with `.filter()`, `.order_by_col()`, `.limit()` |
//! | [`Condition`] / [`builder::Expr`] | Type-safe `WHERE` clause fragments |
//! | [`ActiveModel`] | Change-tracking wrapper — only persists modified columns |
//! | [`MigrationManager`] | Run and rollback schema migrations |
//! | [`MockExecutor`] | In-memory stub for unit tests (no database required) |
//!
//! ## Identifier quoting
//!
//! Every table and column name the ORM generates is double-quoted (see
//! [`quote_ident`]), so reserved words (`order`, `user`, `group`, …) and raw
//! identifiers (`r#type` → column `type`) work. Quoted names are
//! case-sensitive in PostgreSQL: a `#[model(table_name = "Users")]` refers to
//! a table literally named `Users`, not `users`.
//!
//! ## Derive attributes
//!
//! Struct level: `#[model(table_name = "...")]`,
//! `#[model(has_many(Target, fk = "column"))]`.
//! Field level: `#[model(primary_key)]`, `#[model(generated)]` /
//! `#[model(generated = false)]`, `#[model(sql_type = "...")]`,
//! `#[model(belongs_to(Parent))]`. Unknown attributes and Rust types without
//! a known SQL mapping are compile errors:
//!
//! ```compile_fail
//! use chopin_orm::Model;
//! #[derive(Model)]
//! #[model(foo = "x", table_name = "people")] // error: unknown `model` attribute `foo`
//! struct Person { id: i32 }
//! impl chopin_orm::Validate for Person {}
//! ```
//!
//! ```compile_fail
//! use chopin_orm::Model;
//! #[derive(Model)]
//! struct Person {
//!     #[model(primary_key, generatd)] // error: unknown field attribute (typo)
//!     id: i32,
//! }
//! impl chopin_orm::Validate for Person {}
//! ```
//!
//! ```compile_fail
//! use chopin_orm::Model;
//! struct Uuid([u8; 16]);
//! #[derive(Model)]
//! struct Person {
//!     id: i32,
//!     token: Uuid, // error: no SQL type for `Uuid`; add #[model(sql_type = "...")]
//! }
//! impl chopin_orm::Validate for Person {}
//! ```
//!
//! ```compile_fail
//! use chopin_orm::Model;
//! #[derive(Model)]
//! struct Person {
//!     #[model(primary_key, generated = "no")] // error: expected a boolean
//!     id: i32,
//! }
//! impl chopin_orm::Validate for Person {}
//! ```
//!
//! ```compile_fail
//! use chopin_orm::Model;
//! #[derive(Model)]
//! #[model(has_many(fk = "author_id"))] // error: missing target model
//! struct Author { id: i32 }
//! impl chopin_orm::Validate for Author {}
//! ```
//!
//! The same declarations with valid attributes compile:
//!
//! ```
//! use chopin_orm::Model;
//! struct Uuid([u8; 16]);
//! #[derive(Model)]
//! #[model(table_name = "people")]
//! struct Person {
//!     #[model(primary_key, generated = false)]
//!     id: i32,
//!     #[model(sql_type = "TEXT")]
//!     token: String,
//!     score: f32,
//!     small: i16,
//!     blob: Vec<u8>,
//! }
//! impl chopin_orm::Validate for Person {}
//! assert_eq!(<Person as chopin_orm::Model>::table_name(), "people");
//! assert!(<Person as chopin_orm::Model>::generated_columns().is_empty());
//! ```

pub use chopin_orm_macro::Model;
pub use chopin_pg::{
    PgResult, Row, connection::PgConnection, error::PgError, pool::PgPool, types::PgValue,
    types::ToSql,
};

pub mod builder;
pub use builder::{Condition, Order, Page, Paginator, QueryBuilder};
pub mod error;
pub use error::{OrmError, OrmResult};
pub mod active_model;
pub use active_model::ActiveModel;
pub mod migrations;
pub use migrations::{Index, Migration, MigrationManager, MigrationStatus};
pub mod mock;
pub use mock::MockExecutor;
mod sql;
pub use sql::{escape_like, quote_ident, quote_qualified, quote_table};

/// A trait for types that can execute SQL queries and return results.
///
/// Implemented by `PgPool`, `PgConnection`, `Transaction`, `LoggedExecutor`,
/// `MockExecutor`, and `&mut E` for any executor `E` (so a
/// `&mut dyn Executor` can be passed where `impl Executor` is expected).
pub trait Executor {
    /// Executes a command (e.g., INSERT, UPDATE, DELETE) and returns the number of affected rows.
    fn execute(&mut self, query: &str, params: &[&dyn chopin_pg::types::ToSql]) -> OrmResult<u64>;

    /// Executes a query and returns the resulting rows.
    fn query(
        &mut self,
        query: &str,
        params: &[&dyn chopin_pg::types::ToSql],
    ) -> OrmResult<Vec<Row>>;

    /// Runs `f` with an executor bound to a **single database session**.
    ///
    /// Statements that depend on session state — `BEGIN`/`COMMIT`, session
    /// advisory locks, `SET` — must all run on one connection. For a
    /// connection or transaction that is the executor itself (the default);
    /// [`PgPool`] checks out one connection for the whole call, whereas its
    /// plain `execute`/`query` may use a different connection every time.
    fn with_session(
        &mut self,
        f: &mut dyn FnMut(&mut dyn Executor) -> OrmResult<()>,
    ) -> OrmResult<()> {
        let mut this = self;
        f(&mut this)
    }

    /// Whether this executor is currently inside a transaction block.
    ///
    /// Used to nest work with `SAVEPOINT`s instead of `BEGIN`. Defaults to
    /// `false`.
    fn in_transaction(&self) -> bool {
        false
    }
}

impl<E: Executor + ?Sized> Executor for &mut E {
    fn execute(&mut self, query: &str, params: &[&dyn chopin_pg::types::ToSql]) -> OrmResult<u64> {
        (**self).execute(query, params)
    }

    fn query(
        &mut self,
        query: &str,
        params: &[&dyn chopin_pg::types::ToSql],
    ) -> OrmResult<Vec<Row>> {
        (**self).query(query, params)
    }

    fn with_session(
        &mut self,
        f: &mut dyn FnMut(&mut dyn Executor) -> OrmResult<()>,
    ) -> OrmResult<()> {
        (**self).with_session(f)
    }

    fn in_transaction(&self) -> bool {
        (**self).in_transaction()
    }
}

impl Executor for PgPool {
    fn execute(&mut self, query: &str, params: &[&dyn chopin_pg::types::ToSql]) -> OrmResult<u64> {
        self.get()
            .map_err(OrmError::from)?
            .execute(query, params)
            .map_err(OrmError::from)
    }

    fn query(
        &mut self,
        query: &str,
        params: &[&dyn chopin_pg::types::ToSql],
    ) -> OrmResult<Vec<Row>> {
        self.get()
            .map_err(OrmError::from)?
            .query(query, params)
            .map_err(OrmError::from)
    }

    fn with_session(
        &mut self,
        f: &mut dyn FnMut(&mut dyn Executor) -> OrmResult<()>,
    ) -> OrmResult<()> {
        let mut conn = self.get().map_err(OrmError::from)?;
        let conn: &mut PgConnection = &mut conn;
        f(conn)
    }
}

impl Executor for PgConnection {
    fn execute(&mut self, query: &str, params: &[&dyn chopin_pg::types::ToSql]) -> OrmResult<u64> {
        chopin_pg::connection::PgConnection::execute(self, query, params).map_err(OrmError::from)
    }

    fn query(
        &mut self,
        query: &str,
        params: &[&dyn chopin_pg::types::ToSql],
    ) -> OrmResult<Vec<Row>> {
        chopin_pg::connection::PgConnection::query(self, query, params).map_err(OrmError::from)
    }

    fn in_transaction(&self) -> bool {
        chopin_pg::connection::PgConnection::in_transaction(self)
    }
}

/// A database transaction wrapper that automatically rolls back on drop
/// unless explicitly committed.
///
/// This ensures that if a panic or early return occurs, the transaction
/// is safely rolled back rather than leaving the connection in a dirty state.
pub struct Transaction<'a> {
    conn: &'a mut PgConnection,
    committed: bool,
}

impl<'a> Transaction<'a> {
    /// Begins a new transaction on the given connection.
    pub fn begin(conn: &'a mut PgConnection) -> OrmResult<Self> {
        conn.execute("BEGIN", &[]).map_err(OrmError::from)?;
        Ok(Self {
            conn,
            committed: false,
        })
    }

    /// Commits the transaction. Must be called explicitly to persist changes.
    pub fn commit(mut self) -> OrmResult<()> {
        self.committed = true;
        self.conn.execute("COMMIT", &[]).map_err(OrmError::from)?;
        Ok(())
    }

    /// Explicitly rolls back the transaction.
    pub fn rollback(mut self) -> OrmResult<()> {
        self.committed = true; // prevent double-rollback in Drop
        self.conn.execute("ROLLBACK", &[]).map_err(OrmError::from)?;
        Ok(())
    }
}

impl<'a> Drop for Transaction<'a> {
    fn drop(&mut self) {
        if !self.committed {
            // Best-effort rollback on drop — ignore errors since we may be
            // in a panic unwind where the connection is already broken.
            let _ = self.conn.execute("ROLLBACK", &[]);
            #[cfg(feature = "log")]
            log::warn!("Transaction dropped without explicit commit — rolled back");
        }
    }
}

impl<'a> Executor for Transaction<'a> {
    fn execute(&mut self, query: &str, params: &[&dyn chopin_pg::types::ToSql]) -> OrmResult<u64> {
        self.conn.execute(query, params).map_err(OrmError::from)
    }

    fn query(
        &mut self,
        query: &str,
        params: &[&dyn chopin_pg::types::ToSql],
    ) -> OrmResult<Vec<Row>> {
        self.conn.query(query, params).map_err(OrmError::from)
    }

    fn in_transaction(&self) -> bool {
        true
    }
}

pub trait Validate {
    fn validate(&self) -> Result<(), Vec<String>> {
        Ok(()) // Default passes
    }

    /// Converts a validation failure into an `OrmError::Validation`.
    fn validate_or_err(&self) -> OrmResult<()> {
        self.validate().map_err(OrmError::Validation)
    }
}

// ─── SQL generation helpers ──────────────────────────────────────────────────

/// `"a", "b", "c"`
pub(crate) fn quoted_list(cols: &[&str]) -> String {
    cols.iter()
        .map(|c| quote_ident(c))
        .collect::<Vec<_>>()
        .join(", ")
}

/// ` RETURNING "a", "b"` or an empty string.
fn returning_clause(cols: &[&str]) -> String {
    if cols.is_empty() {
        String::new()
    } else {
        format!(" RETURNING {}", quoted_list(cols))
    }
}

/// `INSERT INTO "t" ("a", "b") VALUES ($1, $2)` (or `DEFAULT VALUES` when
/// every column is generated by the database).
fn insert_prefix(table: &str, cols: &[&str]) -> String {
    if cols.is_empty() {
        return format!("INSERT INTO {} DEFAULT VALUES", quote_table(table));
    }
    let bindings: Vec<String> = (1..=cols.len()).map(|i| format!("${}", i)).collect();
    format!(
        "INSERT INTO {} ({}) VALUES ({})",
        quote_table(table),
        quoted_list(cols),
        bindings.join(", ")
    )
}

/// Debug-only check that generated SQL references exactly its parameters.
pub(crate) fn debug_check_placeholders(query: &str, n_params: usize) {
    if cfg!(debug_assertions)
        && let Err(e) = sql::verify_placeholders(query, n_params)
    {
        panic!("chopin-orm generated an invalid statement: {}", e);
    }
}

/// Runs an INSERT/UPSERT and, when the model has generated columns, writes
/// the `RETURNING` values back into it.
fn execute_and_write_back<M: Model>(
    model: &mut M,
    executor: &mut impl Executor,
    query: &str,
    values: &[PgValue],
    gen_cols: &[&str],
) -> OrmResult<()> {
    debug_check_placeholders(query, values.len());
    let params: Vec<&dyn chopin_pg::types::ToSql> = values.iter().map(|v| v as _).collect();
    if gen_cols.is_empty() {
        executor.execute(query, &params)?;
    } else {
        let rows = executor.query(query, &params)?;
        if let Some(row) = rows.first() {
            let mut returned = Vec::with_capacity(gen_cols.len());
            for i in 0..gen_cols.len() {
                returned.push(row.get(i)?);
            }
            model.set_generated_values(returned)?;
        }
    }
    Ok(())
}

/// A generated key column holding `0` or `NULL` has not been assigned by the
/// database yet.
fn is_unassigned_key(value: &PgValue) -> bool {
    matches!(
        value,
        PgValue::Null | PgValue::Int2(0) | PgValue::Int4(0) | PgValue::Int8(0)
    )
}

/// `"a" = $1 AND "b" = $2`, numbering from `first`.
pub(crate) fn pk_where(pk_cols: &[&str], first: usize) -> String {
    pk_cols
        .iter()
        .enumerate()
        .map(|(i, c)| format!("{} = ${}", quote_ident(c), first + i))
        .collect::<Vec<_>>()
        .join(" AND ")
}

pub trait Model: FromRow + Validate + Sized + Send + Sync {
    /// The table name, unquoted (a `.` separates an optional schema).
    fn table_name() -> &'static str;
    /// Primary key column names, unquoted.
    fn primary_key_columns() -> &'static [&'static str];
    /// Columns whose values the database generates (omitted from `INSERT`
    /// and read back with `RETURNING`), unquoted.
    fn generated_columns() -> &'static [&'static str];
    /// All column names in field order, unquoted.
    fn columns() -> &'static [&'static str];
    /// The comma-separated, quoted select list (e.g. `"id", "name"`).
    fn select_clause() -> &'static str;

    fn primary_key_values(&self) -> Vec<PgValue>;
    fn set_generated_values(&mut self, values: Vec<PgValue>) -> OrmResult<()>;
    fn get_values(&self) -> Vec<PgValue>;

    /// Generate the CREATE TABLE statement for this model
    fn create_table_stmt() -> String;

    /// Returns the column definitions `(unquoted name, SQL type and
    /// constraints)` used by [`Model::sync_schema`].
    fn column_definitions() -> Vec<(&'static str, &'static str)>;

    /// Returns the list of indexes to natively enforce during migrations
    fn indexes() -> Vec<Index> {
        vec![]
    }

    /// Execute the CREATE TABLE statement against the database
    fn create_table(executor: &mut impl Executor) -> OrmResult<()> {
        executor.execute(&Self::create_table_stmt(), &[])?;
        Ok(())
    }

    /// Instantiate a `QueryBuilder` for this model dynamically.
    fn find() -> QueryBuilder<Self> {
        QueryBuilder::new()
    }

    /// Creates the table if needed, adds missing columns and creates the
    /// declared [`Model::indexes`].
    ///
    /// Column names are compared case-sensitively against
    /// `information_schema.columns` of the table's schema (the current
    /// schema unless `table_name` is schema-qualified).
    fn sync_schema(executor: &mut impl Executor) -> OrmResult<()> {
        Self::create_table(executor)?;

        let table_name = Self::table_name();
        let rows = match table_name.split_once('.') {
            Some((schema, table)) => {
                let params: Vec<&dyn chopin_pg::types::ToSql> = vec![&schema, &table];
                executor.query(
                    "SELECT column_name FROM information_schema.columns \
                     WHERE table_schema = $1 AND table_name = $2",
                    &params,
                )?
            }
            None => {
                let params: Vec<&dyn chopin_pg::types::ToSql> = vec![&table_name];
                executor.query(
                    "SELECT column_name FROM information_schema.columns \
                     WHERE table_schema = current_schema() AND table_name = $1",
                    &params,
                )?
            }
        };

        let mut existing_cols = Vec::new();
        for row in rows {
            if let Ok(chopin_pg::PgValue::Text(val)) = row.get(0) {
                existing_cols.push(val.clone());
            }
        }

        let definitions = Self::column_definitions();
        for (col_name, col_def) in definitions {
            if !existing_cols.iter().any(|c| c == col_name) {
                let alter_stmt = format!(
                    "ALTER TABLE {} ADD COLUMN {} {}",
                    quote_table(Self::table_name()),
                    quote_ident(col_name),
                    col_def
                );
                executor.execute(&alter_stmt, &[])?;
                #[cfg(feature = "log")]
                log::info!(
                    "Auto-migrated {}: added column {}",
                    Self::table_name(),
                    col_name
                );
            }
        }

        for idx in Self::indexes() {
            let unique = if idx.unique { "UNIQUE " } else { "" };
            let create_idx = format!(
                "CREATE {}INDEX IF NOT EXISTS {} ON {} ({})",
                unique,
                quote_ident(idx.name),
                quote_table(Self::table_name()),
                quoted_list(idx.columns)
            );
            executor.execute(&create_idx, &[])?;
        }

        Ok(())
    }

    /// Insert the model into the database. Generated columns are omitted and
    /// read back via `RETURNING`.
    fn insert(&mut self, executor: &mut impl Executor) -> OrmResult<()> {
        self.validate_or_err()?;
        let gen_cols = Self::generated_columns();

        let mut cols = Vec::new();
        let mut values = Vec::new();
        for (col, val) in Self::columns().iter().zip(self.get_values()) {
            if !gen_cols.contains(col) {
                cols.push(*col);
                values.push(val);
            }
        }

        let query = format!(
            "{}{}",
            insert_prefix(Self::table_name(), &cols),
            returning_clause(gen_cols)
        );
        execute_and_write_back(self, executor, &query, &values, gen_cols)
    }

    /// Insert the model, or update the existing row with the same primary key.
    ///
    /// Semantics:
    /// - If a **generated** primary-key column still holds `0` (or `NULL`),
    ///   the row is new: it is inserted exactly like [`Model::insert`] and
    ///   the database assigns the key (generated keys are never sent).
    /// - Otherwise it runs `INSERT … ON CONFLICT (pk) DO UPDATE SET …` with
    ///   the primary key included, updating every non-key, non-generated
    ///   column (`DO NOTHING` if there are none).
    /// - Non-key generated columns are never written; their current values
    ///   are read back via `RETURNING`.
    ///
    /// Note: upserting an explicit key that does not exist yet inserts it
    /// as-is, without advancing the column's sequence.
    fn upsert(&mut self, executor: &mut impl Executor) -> OrmResult<()> {
        self.validate_or_err()?;
        let all_cols = Self::columns();
        let pk_cols = Self::primary_key_columns();
        let gen_cols = Self::generated_columns();

        if pk_cols.is_empty() {
            return Err(OrmError::ModelError(
                "Cannot upsert without primary keys".to_string(),
            ));
        }

        let values = self.get_values();
        let is_new = all_cols
            .iter()
            .zip(&values)
            .any(|(c, v)| pk_cols.contains(c) && gen_cols.contains(c) && is_unassigned_key(v));
        if is_new {
            return self.insert(executor);
        }

        let mut cols = Vec::new();
        let mut final_values = Vec::new();
        let mut set_clauses = Vec::new();
        for (col, val) in all_cols.iter().zip(values) {
            let is_pk = pk_cols.contains(col);
            if !is_pk && gen_cols.contains(col) {
                continue;
            }
            cols.push(*col);
            final_values.push(val);
            if !is_pk {
                set_clauses.push(format!("{0} = EXCLUDED.{0}", quote_ident(col)));
            }
        }

        // EXCLUDED is a postgres keyword referring to the row proposed for insertion
        let on_conflict = if set_clauses.is_empty() {
            "DO NOTHING".to_string()
        } else {
            format!("DO UPDATE SET {}", set_clauses.join(", "))
        };

        let query = format!(
            "{} ON CONFLICT ({}) {}{}",
            insert_prefix(Self::table_name(), &cols),
            quoted_list(pk_cols),
            on_conflict,
            returning_clause(gen_cols)
        );
        execute_and_write_back(self, executor, &query, &final_values, gen_cols)
    }

    /// Partially update the model, persisting only the specified columns to the database.
    fn update_columns(
        &self,
        executor: &mut impl Executor,
        update_columns: &[&str],
    ) -> OrmResult<Self> {
        self.validate_or_err()?;
        let all_columns = Self::columns();
        let all_values = self.get_values();

        let mut set_clauses = Vec::new();
        let mut query_values = Vec::new();

        for col in update_columns {
            if let Some(pos) = all_columns.iter().position(|c| c == col) {
                query_values.push(all_values[pos].clone());
                set_clauses.push(format!("{} = ${}", quote_ident(col), query_values.len()));
            } else {
                return Err(OrmError::ModelError(format!("Column not found: {}", col)));
            }
        }

        if set_clauses.is_empty() {
            return Err(OrmError::ModelError(
                "No valid columns provided for partial update".into(),
            ));
        }

        let pk_cols = Self::primary_key_columns();
        let where_clause = pk_where(pk_cols, query_values.len() + 1);
        query_values.extend(self.primary_key_values());

        let query = format!(
            "UPDATE {} SET {} WHERE {} RETURNING {}",
            quote_table(Self::table_name()),
            set_clauses.join(", "),
            where_clause,
            Self::select_clause()
        );

        debug_check_placeholders(&query, query_values.len());
        let params_ref: Vec<&dyn chopin_pg::types::ToSql> =
            query_values.iter().map(|v| v as _).collect();
        let rows = executor.query(&query, &params_ref)?;

        if let Some(row) = rows.first() {
            Self::from_row(row)
        } else {
            Err(OrmError::ModelError(
                "Update failed, no rows returned".into(),
            ))
        }
    }

    /// Update the model in the database matching its primary key.
    fn update(&self, executor: &mut impl Executor) -> OrmResult<()> {
        self.validate_or_err()?;
        let cols = Self::columns();
        let pk_cols = Self::primary_key_columns();

        if pk_cols.is_empty() {
            return Err(OrmError::ModelError(
                "Cannot update without primary keys".to_string(),
            ));
        }

        let mut set_clauses = Vec::new();
        let mut query_values = Vec::new();

        for (col, val) in cols.iter().zip(self.get_values()) {
            if !pk_cols.contains(col) {
                query_values.push(val);
                set_clauses.push(format!("{} = ${}", quote_ident(col), query_values.len()));
            }
        }

        if set_clauses.is_empty() {
            return Ok(()); // Nothing to update
        }

        let where_clause = pk_where(pk_cols, query_values.len() + 1);
        query_values.extend(self.primary_key_values());

        let query = format!(
            "UPDATE {} SET {} WHERE {}",
            quote_table(Self::table_name()),
            set_clauses.join(", "),
            where_clause
        );

        debug_check_placeholders(&query, query_values.len());
        let params: Vec<&dyn chopin_pg::types::ToSql> =
            query_values.iter().map(|v| v as _).collect();
        executor.execute(&query, &params)?;
        Ok(())
    }

    /// Delete the model from the database.
    fn delete(&self, executor: &mut impl Executor) -> OrmResult<()> {
        let pk_cols = Self::primary_key_columns();
        if pk_cols.is_empty() {
            return Err(OrmError::ModelError(
                "Cannot delete without primary keys".to_string(),
            ));
        }

        let query = format!(
            "DELETE FROM {} WHERE {}",
            quote_table(Self::table_name()),
            pk_where(pk_cols, 1)
        );

        let pk_values = self.primary_key_values();
        debug_check_placeholders(&query, pk_values.len());
        let params: Vec<&dyn chopin_pg::types::ToSql> = pk_values.iter().map(|v| v as _).collect();

        executor.execute(&query, &params)?;
        Ok(())
    }
}

pub trait FromRow: Sized {
    fn from_row(row: &Row) -> OrmResult<Self>;
}

pub trait ExtractValue: Sized {
    /// Fetch a column by name and convert it.
    fn extract(row: &Row, col: &str) -> OrmResult<Self> {
        row.get_by_name(col)
            .map_err(OrmError::from)
            .and_then(Self::from_pg_value)
    }
    /// Fetch a column by positional index and convert it.
    fn extract_at(row: &Row, index: usize) -> OrmResult<Self> {
        row.get(index)
            .map_err(OrmError::from)
            .and_then(Self::from_pg_value)
    }
    fn from_pg_value(val: PgValue) -> OrmResult<Self>;
}

// Implement ExtractValue for common types
impl ExtractValue for String {
    fn from_pg_value(val: PgValue) -> OrmResult<Self> {
        match val {
            PgValue::Text(s) | PgValue::Range(s) => Ok(s),
            PgValue::Oid(o) => Ok(o.to_string()),
            _ => Err(OrmError::Extraction("Expected Text".into())),
        }
    }
}

impl ExtractValue for i32 {
    fn from_pg_value(val: PgValue) -> OrmResult<Self> {
        match val {
            PgValue::Int4(v) => Ok(v),
            PgValue::Int2(v) => Ok(v as i32),
            PgValue::Oid(o) => {
                i32::try_from(o).map_err(|_| OrmError::Extraction("OID exceeds i32".into()))
            }
            PgValue::Text(s) => s
                .parse()
                .map_err(|_| OrmError::Extraction("Not an i32".into())),
            _ => Err(OrmError::Extraction("Expected Int4".into())),
        }
    }
}

impl ExtractValue for i64 {
    fn from_pg_value(val: PgValue) -> OrmResult<Self> {
        match val {
            PgValue::Int8(v) => Ok(v),
            PgValue::Int4(v) => Ok(v as i64),
            PgValue::Int2(v) => Ok(v as i64),
            PgValue::Oid(o) => Ok(i64::from(o)),
            PgValue::Text(s) => s
                .parse()
                .map_err(|_| OrmError::Extraction("Not an i64".into())),
            _ => Err(OrmError::Extraction("Expected Int8".into())),
        }
    }
}

impl ExtractValue for bool {
    fn from_pg_value(val: PgValue) -> OrmResult<Self> {
        match val {
            PgValue::Bool(v) => Ok(v),
            PgValue::Text(s) => Ok(s == "t" || s == "true" || s == "1"),
            _ => Err(OrmError::Extraction("Expected Bool".into())),
        }
    }
}

impl ExtractValue for f64 {
    fn from_pg_value(val: PgValue) -> OrmResult<Self> {
        match val {
            PgValue::Float8(v) => Ok(v),
            PgValue::Float4(v) => Ok(v as f64),
            PgValue::Text(s) => s
                .parse()
                .map_err(|_| OrmError::Extraction("Not an f64".into())),
            _ => Err(OrmError::Extraction("Expected Float8".into())),
        }
    }
}

// Option wrapper
impl<T: ExtractValue> ExtractValue for Option<T> {
    fn from_pg_value(val: PgValue) -> OrmResult<Self> {
        if let PgValue::Null = val {
            return Ok(None);
        }
        T::from_pg_value(val).map(Some)
    }
}

// ─── f32 ExtractValue ─────────────────────────────────────────────────────────

impl ExtractValue for f32 {
    fn from_pg_value(val: PgValue) -> OrmResult<Self> {
        match val {
            PgValue::Float4(v) => Ok(v),
            PgValue::Float8(v) => Ok(v as f32),
            PgValue::Int4(n) => Ok(n as f32),
            PgValue::Int8(n) => Ok(n as f32),
            PgValue::Int2(n) => Ok(n as f32),
            PgValue::Text(s) => s
                .parse()
                .map_err(|_| OrmError::Extraction(format!("Cannot parse '{}' as f32", s))),
            _ => Err(OrmError::Extraction("Expected Float4".into())),
        }
    }
}

// ─── chrono::NaiveDateTime ExtractValue ───────────────────────────────────────

#[cfg(feature = "chrono")]
const PG_EPOCH_OFFSET_SECS: i64 = 946_684_800;

#[cfg(feature = "chrono")]
impl ExtractValue for chrono::NaiveDateTime {
    fn extract(row: &Row, col: &str) -> OrmResult<Self> {
        let val = row
            .get_by_name(col)
            .map_err(|e| OrmError::Extraction(format!("column '{}': {}", col, e)))?;
        Self::from_pg_value(val)
    }
    fn extract_at(row: &Row, index: usize) -> OrmResult<Self> {
        let val = row
            .get(index)
            .map_err(|e| OrmError::Extraction(format!("index {}: {}", index, e)))?;
        Self::from_pg_value(val)
    }
    fn from_pg_value(val: PgValue) -> OrmResult<Self> {
        match val {
            PgValue::Timestamp(micros) | PgValue::Timestamptz(micros) => {
                let unix_micros = micros + PG_EPOCH_OFFSET_SECS * 1_000_000;
                let secs = unix_micros.div_euclid(1_000_000);
                let nsecs = (unix_micros.rem_euclid(1_000_000) * 1_000) as u32;
                chrono::DateTime::from_timestamp(secs, nsecs)
                    .map(|dt| dt.naive_utc())
                    .ok_or_else(|| {
                        OrmError::Extraction(format!("Invalid timestamp microseconds: {}", micros))
                    })
            }
            PgValue::Text(s) | PgValue::Json(s) => {
                chrono::NaiveDateTime::parse_from_str(&s, "%Y-%m-%d %H:%M:%S%.f")
                    .or_else(|_| chrono::NaiveDateTime::parse_from_str(&s, "%Y-%m-%dT%H:%M:%S%.f"))
                    .or_else(|_| chrono::NaiveDateTime::parse_from_str(&s, "%Y-%m-%d %H:%M:%S"))
                    .map_err(|e| {
                        OrmError::Extraction(format!(
                            "Cannot parse '{}' as NaiveDateTime: {}",
                            s, e
                        ))
                    })
            }
            PgValue::Null => Err(OrmError::Extraction(
                "Cannot extract NaiveDateTime from NULL — use Option<NaiveDateTime>".to_string(),
            )),
            other => Err(OrmError::Extraction(format!(
                "Cannot convert {:?} to NaiveDateTime",
                other
            ))),
        }
    }
}

// ─── rust_decimal::Decimal ExtractValue ───────────────────────────────────────

#[cfg(feature = "decimal")]
impl ExtractValue for rust_decimal::Decimal {
    fn extract(row: &Row, col: &str) -> OrmResult<Self> {
        let val = row
            .get_by_name(col)
            .map_err(|e| OrmError::Extraction(format!("column '{}': {}", col, e)))?;
        Self::from_pg_value(val)
    }
    fn extract_at(row: &Row, index: usize) -> OrmResult<Self> {
        let val = row
            .get(index)
            .map_err(|e| OrmError::Extraction(format!("index {}: {}", index, e)))?;
        Self::from_pg_value(val)
    }
    fn from_pg_value(val: PgValue) -> OrmResult<Self> {
        use std::str::FromStr;
        match val {
            PgValue::Numeric(s) | PgValue::Text(s) => {
                rust_decimal::Decimal::from_str(&s).map_err(|e| {
                    OrmError::Extraction(format!("Cannot parse '{}' as Decimal: {}", s, e))
                })
            }
            PgValue::Float8(v) => rust_decimal::Decimal::from_f64_retain(v).ok_or_else(|| {
                OrmError::Extraction(format!("Cannot convert f64 {} to Decimal", v))
            }),
            PgValue::Float4(v) => {
                rust_decimal::Decimal::from_f64_retain(v as f64).ok_or_else(|| {
                    OrmError::Extraction(format!("Cannot convert f32 {} to Decimal", v))
                })
            }
            PgValue::Int4(n) => Ok(rust_decimal::Decimal::from(n)),
            PgValue::Int8(n) => Ok(rust_decimal::Decimal::from(n)),
            PgValue::Int2(n) => Ok(rust_decimal::Decimal::from(n)),
            PgValue::Null => Err(OrmError::Extraction(
                "Cannot extract Decimal from NULL — use Option<Decimal>".to_string(),
            )),
            other => Err(OrmError::Extraction(format!(
                "Cannot convert {:?} to Decimal",
                other
            ))),
        }
    }
}

// ─── Types decoded by chopin-pg's FromSql ─────────────────────────────────────

macro_rules! extract_via_from_sql {
    ($($t:ty),* $(,)?) => {
        $(
            impl ExtractValue for $t {
                fn from_pg_value(val: PgValue) -> OrmResult<Self> {
                    <$t as chopin_pg::types::FromSql>::from_sql(&val)
                        .map_err(|e| OrmError::Extraction(e.to_string()))
                }
            }
        )*
    };
}

extract_via_from_sql!(
    i16,
    Vec<u8>,
    Vec<i16>,
    Vec<i32>,
    Vec<i64>,
    Vec<f32>,
    Vec<f64>,
    Vec<bool>,
    Vec<String>,
    std::net::IpAddr,
    std::net::Ipv4Addr,
    std::net::Ipv6Addr,
);

pub trait HasForeignKey<M: Model> {
    /// Returns the (unquoted) table name of the child and a list of
    /// `(child_column, parent_column)` mappings.
    fn foreign_key_info() -> (&'static str, Vec<(&'static str, &'static str)>);
}

/// Marker trait for models with a `deleted_at` timestamp column.
///
/// When implemented, `QueryBuilder` can automatically scope queries to exclude
/// soft-deleted rows (via `find_active()`), and the model gains
/// `soft_delete()` and `restore()` helpers.
pub trait SoftDelete: Model {
    /// The column name used for soft-delete timestamps (default: `"deleted_at"`).
    fn deleted_at_column() -> &'static str {
        "deleted_at"
    }

    /// Soft-delete this model by setting `deleted_at = NOW()`.
    fn soft_delete(&self, executor: &mut impl Executor) -> OrmResult<()> {
        let query = format!(
            "UPDATE {} SET {} = NOW() WHERE {}",
            quote_table(Self::table_name()),
            quote_ident(Self::deleted_at_column()),
            pk_where(Self::primary_key_columns(), 1)
        );

        let pk_vals = self.primary_key_values();
        debug_check_placeholders(&query, pk_vals.len());
        let params: Vec<&dyn chopin_pg::types::ToSql> = pk_vals.iter().map(|v| v as _).collect();
        executor.execute(&query, &params)?;
        Ok(())
    }

    /// Restore a soft-deleted model by setting `deleted_at = NULL`.
    fn restore(&self, executor: &mut impl Executor) -> OrmResult<()> {
        let query = format!(
            "UPDATE {} SET {} = NULL WHERE {}",
            quote_table(Self::table_name()),
            quote_ident(Self::deleted_at_column()),
            pk_where(Self::primary_key_columns(), 1)
        );

        let pk_vals = self.primary_key_values();
        debug_check_placeholders(&query, pk_vals.len());
        let params: Vec<&dyn chopin_pg::types::ToSql> = pk_vals.iter().map(|v| v as _).collect();
        executor.execute(&query, &params)?;
        Ok(())
    }

    /// Returns a QueryBuilder pre-scoped to exclude soft-deleted rows.
    fn find_active() -> QueryBuilder<Self> {
        QueryBuilder::new().filter(Condition::new(
            format!(
                "{} IS NULL",
                quote_qualified(Self::table_name(), Self::deleted_at_column())
            ),
            vec![],
        ))
    }

    /// Returns a QueryBuilder that includes soft-deleted rows.
    fn find_with_trashed() -> QueryBuilder<Self> {
        QueryBuilder::new()
    }

    /// Returns a QueryBuilder scoped to only soft-deleted rows.
    fn find_only_trashed() -> QueryBuilder<Self> {
        QueryBuilder::new().filter(Condition::new(
            format!(
                "{} IS NOT NULL",
                quote_qualified(Self::table_name(), Self::deleted_at_column())
            ),
            vec![],
        ))
    }
}

/// Batch insert a slice of models in a single `INSERT` round-trip.
///
/// Generates `INSERT INTO t (cols) VALUES ($1,$2),($3,$4),…` with RETURNING
/// for generated columns. Each model is mutated in-place to receive its
/// generated values (e.g. auto-increment IDs).
pub fn batch_insert<M: Model>(models: &mut [M], executor: &mut impl Executor) -> OrmResult<()> {
    if models.is_empty() {
        return Ok(());
    }

    let all_cols = M::columns();
    let gen_cols = M::generated_columns();

    // Determine insertable columns (non-generated).
    let insert_cols: Vec<&str> = all_cols
        .iter()
        .copied()
        .filter(|c| !gen_cols.contains(c))
        .collect();

    // `DEFAULT VALUES` cannot insert several rows at once.
    if insert_cols.is_empty() {
        for model in models.iter_mut() {
            model.insert(executor)?;
        }
        return Ok(());
    }

    let cols_per_row = insert_cols.len();

    // Collect all values in row-major order.
    let mut all_values: Vec<PgValue> = Vec::with_capacity(models.len() * cols_per_row);
    let mut value_groups: Vec<String> = Vec::with_capacity(models.len());

    for model in models.iter() {
        model.validate_or_err()?;
        let placeholders: Vec<String> = (1..=cols_per_row)
            .map(|i| format!("${}", all_values.len() + i))
            .collect();
        value_groups.push(format!("({})", placeholders.join(", ")));

        for (col, val) in all_cols.iter().zip(model.get_values()) {
            if !gen_cols.contains(col) {
                all_values.push(val);
            }
        }
    }

    let query = format!(
        "INSERT INTO {} ({}) VALUES {}{}",
        quote_table(M::table_name()),
        quoted_list(&insert_cols),
        value_groups.join(", "),
        returning_clause(gen_cols)
    );

    debug_check_placeholders(&query, all_values.len());
    let params: Vec<&dyn chopin_pg::types::ToSql> = all_values.iter().map(|v| v as _).collect();

    if gen_cols.is_empty() {
        executor.execute(&query, &params)?;
    } else {
        let rows = executor.query(&query, &params)?;
        for (model, row) in models.iter_mut().zip(rows.iter()) {
            let mut returned_vals = Vec::with_capacity(gen_cols.len());
            for i in 0..gen_cols.len() {
                returned_vals.push(row.get(i)?);
            }
            model.set_generated_values(returned_vals)?;
        }
    }

    Ok(())
}

/// A transparent middleware executor that intercepts queries and parameters.
///
/// Under the `log` feature flag, this emits `log` debug records containing executed SQL,
/// elapsed execution time, and parameter counts.
pub struct LoggedExecutor<'a, E: Executor + ?Sized> {
    pub inner: &'a mut E,
}

impl<'a, E: Executor + ?Sized> LoggedExecutor<'a, E> {
    /// Wraps an existing `Executor` (like `PgConnection` or `PgPool`) in logging telemetry.
    pub fn new(executor: &'a mut E) -> Self {
        Self { inner: executor }
    }
}

impl<'a, E: Executor + ?Sized> Executor for LoggedExecutor<'a, E> {
    fn execute(&mut self, query: &str, params: &[&dyn chopin_pg::types::ToSql]) -> OrmResult<u64> {
        let start = std::time::Instant::now();
        let res = self.inner.execute(query, params);
        let elapsed = start.elapsed();
        #[cfg(feature = "log")]
        log::debug!(
            "execute ({}ms): {} | params: {:?}",
            elapsed.as_millis(),
            query,
            params.len()
        );
        #[cfg(not(feature = "log"))]
        let _ = elapsed;
        res
    }

    fn query(
        &mut self,
        query: &str,
        params: &[&dyn chopin_pg::types::ToSql],
    ) -> OrmResult<Vec<chopin_pg::Row>> {
        let start = std::time::Instant::now();
        let res = self.inner.query(query, params);
        let elapsed = start.elapsed();
        #[cfg(feature = "log")]
        log::debug!(
            "query ({}ms): {} | params: {:?}",
            elapsed.as_millis(),
            query,
            params.len()
        );
        #[cfg(not(feature = "log"))]
        let _ = elapsed;
        res
    }

    fn with_session(
        &mut self,
        f: &mut dyn FnMut(&mut dyn Executor) -> OrmResult<()>,
    ) -> OrmResult<()> {
        self.inner
            .with_session(&mut |session| f(&mut LoggedExecutor::new(session)))
    }

    fn in_transaction(&self) -> bool {
        self.inner.in_transaction()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_range_and_oid() {
        assert_eq!(
            String::from_pg_value(PgValue::Range("[1,5)".into())).unwrap(),
            "[1,5)"
        );
        assert_eq!(String::from_pg_value(PgValue::Oid(42)).unwrap(), "42");
        assert_eq!(i32::from_pg_value(PgValue::Oid(42)).unwrap(), 42);
        assert!(i32::from_pg_value(PgValue::Oid(3_000_000_000)).is_err());
        assert_eq!(
            i64::from_pg_value(PgValue::Oid(3_000_000_000)).unwrap(),
            3_000_000_000
        );
    }

    // ─── Minimal test model ──────────────────────────────────────────────────

    struct TestItem {
        pub id: i32,
        pub name: String,
    }

    impl Validate for TestItem {}

    impl FromRow for TestItem {
        fn from_row(_row: &Row) -> OrmResult<Self> {
            Ok(Self {
                id: 0,
                name: String::new(),
            })
        }
    }

    impl Model for TestItem {
        fn table_name() -> &'static str {
            "items"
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
            if let Some(PgValue::Int4(v)) = vals.first() {
                self.id = *v;
            }
            vals.clear();
            Ok(())
        }
        fn get_values(&self) -> Vec<PgValue> {
            vec![PgValue::Int4(self.id), PgValue::Text(self.name.clone())]
        }
        fn create_table_stmt() -> String {
            String::new()
        }
        fn column_definitions() -> Vec<(&'static str, &'static str)> {
            vec![]
        }
    }

    // ─── SoftDelete model ────────────────────────────────────────────────────

    struct SoftItem {
        pub id: i32,
    }

    impl Validate for SoftItem {}

    impl FromRow for SoftItem {
        fn from_row(_row: &Row) -> OrmResult<Self> {
            Ok(Self { id: 0 })
        }
    }

    impl Model for SoftItem {
        fn table_name() -> &'static str {
            "soft_items"
        }
        fn primary_key_columns() -> &'static [&'static str] {
            &["id"]
        }
        fn generated_columns() -> &'static [&'static str] {
            &["id"]
        }
        fn columns() -> &'static [&'static str] {
            &["id", "name", "deleted_at"]
        }
        fn select_clause() -> &'static str {
            "\"id\", \"name\", \"deleted_at\""
        }
        fn primary_key_values(&self) -> Vec<PgValue> {
            vec![PgValue::Int4(self.id)]
        }
        fn set_generated_values(&mut self, _vals: Vec<PgValue>) -> OrmResult<()> {
            Ok(())
        }
        fn get_values(&self) -> Vec<PgValue> {
            vec![]
        }
        fn create_table_stmt() -> String {
            String::new()
        }
        fn column_definitions() -> Vec<(&'static str, &'static str)> {
            vec![]
        }
    }

    impl SoftDelete for SoftItem {}

    // ─── Tests ───────────────────────────────────────────────────────────────

    fn sql_of(qb: QueryBuilder<SoftItem>) -> String {
        qb.build_query().unwrap().0
    }

    #[test]
    fn test_soft_delete_find_active_scope() {
        assert_eq!(
            sql_of(SoftItem::find_active()),
            "SELECT \"id\", \"name\", \"deleted_at\" FROM \"soft_items\" WHERE \"soft_items\".\"deleted_at\" IS NULL"
        );
    }

    #[test]
    fn test_soft_delete_find_with_trashed() {
        assert_eq!(
            sql_of(SoftItem::find_with_trashed()),
            "SELECT \"id\", \"name\", \"deleted_at\" FROM \"soft_items\""
        );
    }

    #[test]
    fn test_soft_delete_find_only_trashed() {
        assert_eq!(
            sql_of(SoftItem::find_only_trashed()),
            "SELECT \"id\", \"name\", \"deleted_at\" FROM \"soft_items\" WHERE \"soft_items\".\"deleted_at\" IS NOT NULL"
        );
    }

    #[test]
    fn test_soft_delete_and_restore_sql() {
        let mut mock = MockExecutor::new();
        let item = SoftItem { id: 7 };
        item.soft_delete(&mut mock).unwrap();
        item.restore(&mut mock).unwrap();
        assert_eq!(
            mock.executed_queries[0].0,
            "UPDATE \"soft_items\" SET \"deleted_at\" = NOW() WHERE \"id\" = $1"
        );
        assert_eq!(
            mock.executed_queries[1].0,
            "UPDATE \"soft_items\" SET \"deleted_at\" = NULL WHERE \"id\" = $1"
        );
        assert_eq!(mock.executed_params[1], vec![PgValue::Int4(7)]);
    }

    #[test]
    fn test_batch_insert_builds_correct_sql() {
        let mut mock = MockExecutor::new();
        // Queue two rows of generated IDs.
        mock.push_result(vec![mock_row!("id" => 1), mock_row!("id" => 2)]);

        let mut items = vec![
            TestItem {
                id: 0,
                name: "a".into(),
            },
            TestItem {
                id: 0,
                name: "b".into(),
            },
        ];

        batch_insert(&mut items, &mut mock).unwrap();

        // Verify generated IDs were set back.
        assert_eq!(items[0].id, 1);
        assert_eq!(items[1].id, 2);

        // Verify the SQL shape.
        assert_eq!(mock.executed_queries.len(), 1);
        assert_eq!(
            mock.executed_queries[0].0,
            "INSERT INTO \"items\" (\"name\") VALUES ($1), ($2) RETURNING \"id\""
        );
        assert_eq!(
            mock.executed_params[0],
            vec![PgValue::Text("a".into()), PgValue::Text("b".into())]
        );
    }

    #[test]
    fn test_batch_insert_empty_slice() {
        let mut mock = MockExecutor::new();
        let mut items: Vec<TestItem> = vec![];
        batch_insert(&mut items, &mut mock).unwrap();
        assert!(mock.executed_queries.is_empty());
    }

    #[test]
    fn test_crud_sql_is_quoted() {
        let mut mock = MockExecutor::new();
        mock.push_result(vec![mock_row!("id" => 5)]);
        let mut item = TestItem {
            id: 0,
            name: "n".into(),
        };
        item.insert(&mut mock).unwrap();
        assert_eq!(item.id, 5);
        item.update(&mut mock).unwrap();
        item.delete(&mut mock).unwrap();
        let q: Vec<&str> = mock
            .executed_queries
            .iter()
            .map(|(s, _)| s.as_str())
            .collect();
        assert_eq!(
            q,
            vec![
                "INSERT INTO \"items\" (\"name\") VALUES ($1) RETURNING \"id\"",
                "UPDATE \"items\" SET \"name\" = $1 WHERE \"id\" = $2",
                "DELETE FROM \"items\" WHERE \"id\" = $1",
            ]
        );
        assert_eq!(
            mock.executed_params[1],
            vec![PgValue::Text("n".into()), PgValue::Int4(5)]
        );
    }

    #[test]
    fn test_upsert_new_row_does_not_send_generated_pk() {
        let mut mock = MockExecutor::new();
        mock.push_result(vec![mock_row!("id" => 9)]);
        let mut item = TestItem {
            id: 0,
            name: "new".into(),
        };
        item.upsert(&mut mock).unwrap();
        assert_eq!(item.id, 9);
        assert_eq!(
            mock.executed_queries[0].0,
            "INSERT INTO \"items\" (\"name\") VALUES ($1) RETURNING \"id\""
        );
    }

    #[test]
    fn test_upsert_existing_row_conflicts_on_pk() {
        let mut mock = MockExecutor::new();
        mock.push_result(vec![mock_row!("id" => 3)]);
        let mut item = TestItem {
            id: 3,
            name: "old".into(),
        };
        item.upsert(&mut mock).unwrap();
        assert_eq!(
            mock.executed_queries[0].0,
            "INSERT INTO \"items\" (\"id\", \"name\") VALUES ($1, $2) ON CONFLICT (\"id\") DO UPDATE SET \"name\" = EXCLUDED.\"name\" RETURNING \"id\""
        );
        assert_eq!(
            mock.executed_params[0],
            vec![PgValue::Int4(3), PgValue::Text("old".into())]
        );
    }

    #[test]
    fn test_update_columns_sql() {
        let mut mock = MockExecutor::new();
        mock.push_result(vec![mock_row!("id" => 3, "name" => "x")]);
        let item = TestItem {
            id: 3,
            name: "x".into(),
        };
        item.update_columns(&mut mock, &["name"]).unwrap();
        assert_eq!(
            mock.executed_queries[0].0,
            "UPDATE \"items\" SET \"name\" = $1 WHERE \"id\" = $2 RETURNING \"id\", \"name\""
        );
        assert!(item.update_columns(&mut mock, &["nope"]).is_err());
    }

    #[test]
    fn test_with_session_default_runs_on_self() {
        let mut mock = MockExecutor::new();
        mock.with_session(&mut |s| {
            s.execute("SELECT 1", &[])?;
            Ok(())
        })
        .unwrap();
        let mut logged = LoggedExecutor::new(&mut mock);
        logged
            .with_session(&mut |s| {
                assert!(!s.in_transaction());
                s.execute("SELECT 2", &[])?;
                Ok(())
            })
            .unwrap();
        assert_eq!(mock.executed_queries.len(), 2);
    }

    #[test]
    fn test_extract_value_extra_types() {
        assert_eq!(i16::from_pg_value(PgValue::Int2(4)).unwrap(), 4);
        assert_eq!(
            Vec::<u8>::from_pg_value(PgValue::Bytes(vec![1, 2])).unwrap(),
            vec![1, 2]
        );
        assert_eq!(
            Vec::<String>::from_pg_value(PgValue::Array(vec![PgValue::Text("a".into())])).unwrap(),
            vec!["a".to_string()]
        );
        assert!(
            Option::<Vec<u8>>::from_pg_value(PgValue::Null)
                .unwrap()
                .is_none()
        );
        assert!(i16::from_pg_value(PgValue::Bool(true)).is_err());
    }
}
