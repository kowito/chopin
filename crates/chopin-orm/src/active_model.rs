//! Change-tracking model wrapper for targeted `INSERT` and `UPDATE` queries.
//!
//! An [`ActiveModel<M>`] wraps a [`Model`]-derived struct and tracks which
//! fields have been explicitly set.  Only `Set` columns are included in the
//! generated SQL — unset columns are omitted entirely.
//!
//! ```rust,ignore
//! use chopin_orm::ActiveModel;
//!
//! // Partial update — only the `email` column is written:
//! let mut am = ActiveModel::from(user);
//! am.set("email", "new@example.com".to_string());
//! am.save(&mut pool)?;
//! ```
use crate::{
    Executor, Model, OrmError, OrmResult, PgValue, debug_check_placeholders, pk_where, quote_ident,
    quote_table, quoted_list,
};
#[derive(Clone, Debug, PartialEq)]
pub enum ActiveValue<V> {
    /// The value has been explicitly set and should be persisted.
    Set(V),
    /// The value remains unchanged from its last known database state.
    Unchanged(V),
    /// The value has never been set and is missing for this operation.
    NotSet,
}

impl<V> ActiveValue<V> {
    /// Returns true if the value is `Set`.
    pub fn is_set(&self) -> bool {
        matches!(self, Self::Set(_))
    }

    /// Unwraps the inner value, if present.
    pub fn into_value(self) -> Option<V> {
        match self {
            Self::Set(v) | Self::Unchanged(v) => Some(v),
            Self::NotSet => None,
        }
    }
}

/// A smart wrapper around a `Model` tracking modified columns dynamically.
///
/// Used to perform targeted, minimal `UPDATE` or `INSERT` queries that only
/// persist the columns that have actually changed.
pub struct ActiveModel<M: Model> {
    /// The underlying model instance.
    pub inner: M,
    /// Columns and their corresponding `ActiveValue` states.
    changes: Vec<(&'static str, ActiveValue<PgValue>)>,
    /// Whether this represents a new (unsaved) record.
    is_new: bool,
}

impl<M: Model> ActiveModel<M> {
    /// Create a new `ActiveModel` for an entity that hasn't been saved yet.
    pub fn new_insert(model: M) -> Self {
        Self {
            inner: model,
            changes: Vec::new(),
            is_new: true,
        }
    }

    /// Wrap an existing model into an `ActiveModel` state tracker for updates.
    pub fn from_model(model: M) -> Self {
        Self {
            inner: model,
            changes: Vec::new(),
            is_new: false,
        }
    }

    /// Flag a column as modified and stage its value for an upcoming transaction.
    ///
    /// `column` must be one of the model's (unquoted) column names; unknown
    /// names make the next `insert`/`update`/`save` fail.
    pub fn set<T: crate::ToSql>(&mut self, column: &'static str, value: T) {
        let sql_val = value.to_sql();
        if let Some(existing) = self.changes.iter_mut().find(|(c, _)| *c == column) {
            existing.1 = ActiveValue::Set(sql_val);
        } else {
            self.changes.push((column, ActiveValue::Set(sql_val)));
        }
    }

    /// Returns whether any columns have been modified.
    pub fn has_changes(&self) -> bool {
        self.changes.iter().any(|(_, v)| v.is_set())
    }

    /// Returns the list of changed column names.
    pub fn changed_columns(&self) -> Vec<&'static str> {
        self.changes
            .iter()
            .filter(|(_, v)| v.is_set())
            .map(|(c, _)| *c)
            .collect()
    }

    /// Evaluates whether the underlying model has not been persisted yet.
    pub fn is_new(&self) -> bool {
        self.is_new
    }

    /// Validates the model, returning an error if validation fails.
    fn validate(&self) -> OrmResult<()> {
        self.inner.validate_or_err()
    }

    /// Intelligently issues an `INSERT` or `UPDATE` depending on `is_new()` state.
    ///
    /// Validates the model before persisting.
    pub fn save(&mut self, executor: &mut impl Executor) -> OrmResult<()> {
        self.validate()?;
        if self.is_new() {
            self.insert(executor)?;
            self.is_new = false;
            Ok(())
        } else {
            self.update(executor)
        }
    }

    /// Returns an error if a staged column is not one of `M`'s columns.
    ///
    /// Column names passed to [`ActiveModel::set`] end up in the generated
    /// SQL, so they are checked against the model before any statement runs.
    fn check_columns(&self) -> OrmResult<()> {
        for (col, _) in &self.changes {
            if !M::columns().contains(col) {
                return Err(OrmError::ModelError(format!(
                    "unknown column `{}` for table `{}`",
                    col,
                    M::table_name()
                )));
            }
        }
        Ok(())
    }

    /// Executes a minimal `INSERT` using only tracked changes.
    ///
    /// Validates the model before persisting.
    pub fn insert(&mut self, executor: &mut impl Executor) -> OrmResult<()> {
        self.validate()?;

        // If no changes, fall back to inserting everything from the inner model
        if !self.has_changes() {
            return self.inner.insert(executor);
        }
        self.check_columns()?;

        let mut cols = Vec::new();
        let mut vals = Vec::new();
        for (c, v) in &self.changes {
            if let ActiveValue::Set(val) = v {
                cols.push(*c);
                vals.push(val.clone());
            }
        }

        let bindings: Vec<String> = (1..=cols.len()).map(|i| format!("${}", i)).collect();
        let query = format!(
            "INSERT INTO {} ({}) VALUES ({}) RETURNING {}",
            quote_table(M::table_name()),
            quoted_list(&cols),
            bindings.join(", "),
            quoted_list(M::columns())
        );

        debug_check_placeholders(&query, vals.len());
        let params: Vec<&dyn chopin_pg::types::ToSql> = vals.iter().map(|v| v as _).collect();
        let rows = executor.query(&query, &params)?;

        if let Some(row) = rows.first() {
            self.inner = M::from_row(row)?;
            self.changes.clear();
            Ok(())
        } else {
            Err(OrmError::ModelError(
                "Insert failed, no rows returned".to_string(),
            ))
        }
    }

    /// Executes a focused `UPDATE` persisting only the changed columns.
    ///
    /// Validates the model before persisting. No-op if nothing has changed.
    pub fn update(&mut self, executor: &mut impl Executor) -> OrmResult<()> {
        self.validate()?;
        if !self.has_changes() {
            return Ok(());
        }
        self.check_columns()?;

        let mut set_clauses = Vec::new();
        let mut query_values = Vec::new();

        for (col, val) in &self.changes {
            if let ActiveValue::Set(v) = val {
                query_values.push(v.clone());
                set_clauses.push(format!("{} = ${}", quote_ident(col), query_values.len()));
            }
        }

        let where_clause = pk_where(M::primary_key_columns(), query_values.len() + 1);
        query_values.extend(self.inner.primary_key_values());

        let query = format!(
            "UPDATE {} SET {} WHERE {} RETURNING {}",
            quote_table(M::table_name()),
            set_clauses.join(", "),
            where_clause,
            quoted_list(M::columns())
        );

        debug_check_placeholders(&query, query_values.len());
        let params: Vec<&dyn chopin_pg::types::ToSql> =
            query_values.iter().map(|v| v as _).collect();
        let rows = executor.query(&query, &params)?;

        if let Some(row) = rows.first() {
            self.inner = M::from_row(row)?;
            self.changes.clear();
            Ok(())
        } else {
            Err(OrmError::ModelError(
                "Update failed, no rows returned".to_string(),
            ))
        }
    }
}

impl<M: Model> From<M> for ActiveModel<M> {
    fn from(model: M) -> Self {
        ActiveModel::from_model(model)
    }
}

#[cfg(test)]
#[allow(dead_code)]
mod tests {
    use super::*;
    use crate as chopin_orm;
    use crate::{MockExecutor, mock_row};

    #[derive(crate::Model, Debug, Clone, PartialEq)]
    #[model(table_name = "user")]
    pub struct Account {
        #[model(primary_key)]
        pub id: i32,
        pub order: i32,
        pub r#type: String,
    }
    impl crate::Validate for Account {}

    #[test]
    fn test_active_model_update_quotes_and_validates_columns() {
        let mut mock = MockExecutor::new();
        mock.push_result(vec![mock_row!("id" => 1, "order" => 2, "type" => "t")]);
        let mut am = ActiveModel::from_model(Account {
            id: 1,
            order: 1,
            r#type: "t".into(),
        });
        am.set("order", 2);
        am.update(&mut mock).unwrap();
        assert_eq!(
            mock.executed_queries[0].0,
            r#"UPDATE "user" SET "order" = $1 WHERE "id" = $2 RETURNING "id", "order", "type""#
        );
        assert_eq!(am.inner.order, 2);

        am.set("order; DROP TABLE x", 3);
        assert!(am.update(&mut mock).is_err());
        assert_eq!(mock.executed_queries.len(), 1);
    }

    #[test]
    fn test_active_model_insert_sql() {
        let mut mock = MockExecutor::new();
        mock.push_result(vec![mock_row!("id" => 4, "order" => 9, "type" => "x")]);
        let mut am = ActiveModel::new_insert(Account {
            id: 0,
            order: 0,
            r#type: String::new(),
        });
        am.set("order", 9);
        am.set("type", "x");
        am.save(&mut mock).unwrap();
        assert_eq!(
            mock.executed_queries[0].0,
            r#"INSERT INTO "user" ("order", "type") VALUES ($1, $2) RETURNING "id", "order", "type""#
        );
        assert_eq!(am.inner.id, 4);
        assert!(!am.is_new());
    }
}
