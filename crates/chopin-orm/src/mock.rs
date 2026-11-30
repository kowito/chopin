//! In-memory [`MockExecutor`] for unit-testing ORM code without a live database.
//!
//! Pre-queue result sets with [`MockExecutor::push_result`]; they are consumed
//! in FIFO order as queries run.  Inspect all executed SQL with
//! [`MockExecutor::executed_queries`] and the bound values with
//! [`MockExecutor::executed_params`].
//!
//! Every statement is checked before it is recorded: its `$n` placeholders
//! must be exactly `$1..=$n` for the `n` parameters supplied, otherwise the
//! call fails — so placeholder-numbering bugs surface in unit tests.
//!
//! ```rust,ignore
//! use chopin_orm::MockExecutor;
//!
//! let mut mock = MockExecutor::new();
//! mock.push_result(vec![/* mock_row!(...) */]);
//!
//! let users = User::find().all(&mut mock)?;
//! assert_eq!(mock.executed_queries[0].0, "SELECT ...");
//! ```
use crate::{Executor, OrmResult, PgValue};
use chopin_pg::Row;
use std::collections::VecDeque;

/// An in-memory testing stub satisfying the `Executor` trait without PostgreSQL connections.
///
/// Queues mock results that are drained in FIFO order as queries are executed.
pub struct MockExecutor {
    /// Records all executed queries as `(sql, param_count)` tuples.
    pub executed_queries: Vec<(String, usize)>,
    /// The parameter values bound to each entry of `executed_queries`
    /// (same index).
    pub executed_params: Vec<Vec<PgValue>>,
    mocked_results: VecDeque<Vec<Row>>,
}

impl MockExecutor {
    pub fn new() -> Self {
        Self {
            executed_queries: Vec::new(),
            executed_params: Vec::new(),
            mocked_results: VecDeque::new(),
        }
    }

    /// Enqueues a set of rows to be returned by the next `query()` call.
    pub fn push_result(&mut self, rows: Vec<Row>) {
        self.mocked_results.push_back(rows);
    }

    /// Returns the number of remaining mocked result sets.
    pub fn remaining_results(&self) -> usize {
        self.mocked_results.len()
    }

    /// Returns the SQL and parameter values of the most recent statement.
    pub fn last_query(&self) -> Option<(&str, &[PgValue])> {
        let (sql, _) = self.executed_queries.last()?;
        let params = self.executed_params.last()?;
        Some((sql.as_str(), params.as_slice()))
    }

    /// Clears all recorded queries and remaining mocked results.
    pub fn reset(&mut self) {
        self.executed_queries.clear();
        self.executed_params.clear();
        self.mocked_results.clear();
    }

    fn record(&mut self, query: &str, params: &[&dyn chopin_pg::types::ToSql]) -> OrmResult<()> {
        crate::sql::verify_placeholders(query, params.len())?;
        self.executed_queries
            .push((query.to_string(), params.len()));
        self.executed_params
            .push(params.iter().map(|p| p.to_sql()).collect());
        Ok(())
    }
}

impl Default for MockExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl Executor for MockExecutor {
    fn execute(&mut self, query: &str, params: &[&dyn chopin_pg::types::ToSql]) -> OrmResult<u64> {
        self.record(query, params)?;
        Ok(1)
    }

    fn query(
        &mut self,
        query: &str,
        params: &[&dyn chopin_pg::types::ToSql],
    ) -> OrmResult<Vec<Row>> {
        self.record(query, params)?;
        if let Some(rows) = self.mocked_results.pop_front() {
            Ok(rows)
        } else {
            Ok(vec![])
        }
    }
}

/// Constructs a sequence-free structurally valid `chopin_pg::Row` from literal tuple representations.
///
/// Useful directly within `MockExecutor::push_result`.
#[macro_export]
macro_rules! mock_row {
    ( $( $name:expr => $val:expr ),* $(,)? ) => {
        {
            let mut names: Vec<&str> = Vec::new();
            let mut vals: Vec<$crate::PgValue> = Vec::new();
            $(
                names.push($name);
                vals.push($crate::ToSql::to_sql(&$val));
            )*
            $crate::Row::mock(&names, &vals)
        }
    };
}

#[cfg(test)]
#[allow(dead_code)]
mod tests {
    use super::*;
    use crate as chopin_orm;
    use crate::{Model, builder::ColumnTrait};

    #[derive(Model, Debug, Clone, PartialEq)]
    #[model(table_name = "tester")]
    pub struct Tester {
        #[model(primary_key)]
        pub id: i32,
        pub name: String,
    }
    impl crate::Validate for Tester {}

    #[test]
    fn test_mock_executor() {
        let mut mock = MockExecutor::new();
        mock.push_result(vec![
            mock_row!("id" => 1, "name" => "Alice"),
            mock_row!("id" => 2, "name" => "Bob"),
        ]);

        let results = Tester::find()
            .filter(TesterColumn::id.gt(0))
            .all(&mut mock)
            .unwrap();

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].name, "Alice");
        assert_eq!(results[1].name, "Bob");
        assert_eq!(mock.executed_queries.len(), 1);
        assert_eq!(
            mock.executed_queries[0].0,
            "SELECT \"id\", \"name\" FROM \"tester\" WHERE \"tester\".\"id\" > $1"
        );
        assert_eq!(mock.executed_params[0], vec![PgValue::Int4(0)]);
        assert_eq!(mock.last_query().unwrap().1, &[PgValue::Int4(0)][..]);
    }

    #[test]
    fn test_mock_executor_rejects_placeholder_mismatch() {
        let mut mock = MockExecutor::new();
        assert!(mock.execute("SELECT $1, $2", &[&1i32]).is_err());
        assert!(mock.execute("SELECT 1", &[&1i32]).is_err());
        assert!(mock.query("SELECT '$1'", &[]).is_ok());
        assert_eq!(mock.executed_queries.len(), 1);
        assert_eq!(mock.executed_params.len(), 1);
        mock.reset();
        assert!(mock.executed_queries.is_empty() && mock.executed_params.is_empty());
    }
}
