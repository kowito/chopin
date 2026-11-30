//! Database schema migration runner.
//!
//! Implement the [`Migration`] trait for each schema change, then register
//! all migrations with [`MigrationManager`] to run or roll them back:
//!
//! ```rust,ignore
//! use chopin_orm::migrations::{Migration, MigrationManager};
//! use chopin_orm::{Executor, OrmResult};
//!
//! struct CreateUsers;
//! impl Migration for CreateUsers {
//!     fn name(&self) -> &'static str { "001_create_users" }
//!     fn up(&self, exec: &mut dyn Executor) -> OrmResult<()> {
//!         exec.execute("CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL)", &[])?;
//!         Ok(())
//!     }
//!     fn down(&self, exec: &mut dyn Executor) -> OrmResult<()> {
//!         exec.execute("DROP TABLE users", &[])?;
//!         Ok(())
//!     }
//! }
//!
//! MigrationManager::up(&mut pool, &[&CreateUsers])?;          // apply pending
//! MigrationManager::down_steps(&mut pool, &[&CreateUsers], 1)?; // revert the last one
//! ```
//!
//! Applied migrations are tracked in a `__chopin_migrations` ledger table.
//!
//! ## Guarantees
//!
//! - **Atomic steps.** Each migration and its ledger row run in one
//!   transaction (a `SAVEPOINT` if the executor is already inside a
//!   transaction), so a failing migration leaves neither schema changes nor
//!   a ledger row behind. Opt out per migration with
//!   [`Migration::transactional`] for statements PostgreSQL refuses to run in
//!   a transaction (e.g. `CREATE INDEX CONCURRENTLY`).
//! - **No concurrent runs.** `up`/`down`/`down_steps` hold a session-level
//!   `pg_advisory_lock` for the whole run, so several application instances
//!   starting at once apply each migration exactly once.
//! - **One session.** All statements of a run use a single connection (see
//!   [`Executor::with_session`]), even when given a [`crate::PgPool`].
use crate::{Executor, OrmResult};
use std::collections::HashSet;

/// Advisory lock key held while migrations run (ASCII `"chopinmg"`).
pub const MIGRATION_LOCK_KEY: i64 = 0x6368_6f70_696e_6d67;

pub trait Migration {
    /// A unique name identifying this migration (e.g., "001_create_users").
    fn name(&self) -> &'static str;
    /// Apply this migration.
    fn up(&self, executor: &mut dyn Executor) -> OrmResult<()>;
    /// Revert this migration.
    fn down(&self, executor: &mut dyn Executor) -> OrmResult<()>;
    /// Whether to run this migration (and its ledger update) inside a
    /// transaction. Defaults to `true`; return `false` for statements that
    /// cannot run in a transaction block, accepting that a failure part-way
    /// through is not rolled back.
    fn transactional(&self) -> bool {
        true
    }
}

/// Represents the status of a single migration.
#[derive(Debug, Clone)]
pub struct MigrationStatus {
    pub name: String,
    pub applied: bool,
}

/// Coordinates the execution, rollback, and status reporting of database migrations.
pub struct MigrationManager;

const LEDGER_INSERT: &str = "INSERT INTO __chopin_migrations (name) VALUES ($1)";
const LEDGER_DELETE: &str = "DELETE FROM __chopin_migrations WHERE name = $1";

impl MigrationManager {
    /// Creates the internal `__chopin_migrations` ledger table if it does not exist.
    pub fn ensure_migrations_table(executor: &mut dyn Executor) -> OrmResult<()> {
        let sql = r#"
            CREATE TABLE IF NOT EXISTS __chopin_migrations (
                name TEXT PRIMARY KEY,
                applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
            )
        "#;
        executor.execute(sql, &[])?;
        Ok(())
    }

    fn applied_names(executor: &mut dyn Executor) -> OrmResult<HashSet<String>> {
        let rows = executor.query("SELECT name FROM __chopin_migrations", &[])?;
        let mut names = HashSet::with_capacity(rows.len());
        for row in rows {
            if let crate::PgValue::Text(name) = row.get(0)? {
                names.insert(name);
            }
        }
        Ok(names)
    }

    /// Returns the status of each migration (applied or pending).
    pub fn status(
        executor: &mut dyn Executor,
        migrations: &[&dyn Migration],
    ) -> OrmResult<Vec<MigrationStatus>> {
        Self::ensure_migrations_table(executor)?;
        let applied = Self::applied_names(executor)?;
        Ok(migrations
            .iter()
            .map(|m| MigrationStatus {
                name: m.name().to_string(),
                applied: applied.contains(m.name()),
            })
            .collect())
    }

    /// Runs `body` on one session while holding the migration advisory lock.
    fn locked(
        executor: &mut dyn Executor,
        body: &mut dyn FnMut(&mut dyn Executor) -> OrmResult<()>,
    ) -> OrmResult<()> {
        executor.with_session(&mut |session| {
            session.execute("SELECT pg_advisory_lock($1)", &[&MIGRATION_LOCK_KEY])?;
            let result = Self::ensure_migrations_table(session).and_then(|_| body(session));
            let unlock = session.execute("SELECT pg_advisory_unlock($1)", &[&MIGRATION_LOCK_KEY]);
            result?;
            unlock?;
            Ok(())
        })
    }

    /// Runs `step` atomically: inside `BEGIN`/`COMMIT`, or a savepoint when
    /// the session already is in a transaction.
    fn atomic(
        session: &mut dyn Executor,
        transactional: bool,
        step: &mut dyn FnMut(&mut dyn Executor) -> OrmResult<()>,
    ) -> OrmResult<()> {
        if !transactional {
            return step(session);
        }
        let nested = session.in_transaction();
        session.execute(
            if nested {
                "SAVEPOINT chopin_migration"
            } else {
                "BEGIN"
            },
            &[],
        )?;
        match step(session) {
            Ok(()) => {
                session.execute(
                    if nested {
                        "RELEASE SAVEPOINT chopin_migration"
                    } else {
                        "COMMIT"
                    },
                    &[],
                )?;
                Ok(())
            }
            Err(e) => {
                // Best effort: the original error is what matters.
                if nested {
                    let _ = session.execute("ROLLBACK TO SAVEPOINT chopin_migration", &[]);
                    let _ = session.execute("RELEASE SAVEPOINT chopin_migration", &[]);
                } else {
                    let _ = session.execute("ROLLBACK", &[]);
                }
                Err(e)
            }
        }
    }

    /// Applies all pending migrations in order.
    ///
    /// Each migration runs atomically together with its ledger row, under
    /// the migration advisory lock (see the [module docs](self)). Stops at
    /// the first failure; migrations applied before it stay applied.
    pub fn up(executor: &mut dyn Executor, migrations: &[&dyn Migration]) -> OrmResult<()> {
        Self::locked(executor, &mut |session| {
            // Read the ledger after taking the lock: another instance may
            // have just applied some migrations.
            let applied = Self::applied_names(session)?;
            for m in migrations {
                let name = m.name();
                if applied.contains(name) {
                    continue;
                }
                #[cfg(feature = "log")]
                log::info!("Applying migration: {}", name);
                Self::atomic(session, m.transactional(), &mut |tx| {
                    m.up(tx)?;
                    tx.execute(LEDGER_INSERT, &[&name])?;
                    Ok(())
                })?;
                #[cfg(feature = "log")]
                log::info!("Successfully applied: {}", name);
            }
            Ok(())
        })
    }

    /// Reverts **all** applied migrations, in reverse order.
    ///
    /// Equivalent to `down_steps(executor, migrations, usize::MAX)`.
    pub fn down(executor: &mut dyn Executor, migrations: &[&dyn Migration]) -> OrmResult<()> {
        Self::down_steps(executor, migrations, usize::MAX).map(|_| ())
    }

    /// Reverts the last `steps` applied migrations — walking `migrations`
    /// from the end and skipping ones that are not applied — and returns how
    /// many were reverted.
    ///
    /// Each revert runs atomically with its ledger delete, under the
    /// migration advisory lock.
    pub fn down_steps(
        executor: &mut dyn Executor,
        migrations: &[&dyn Migration],
        steps: usize,
    ) -> OrmResult<usize> {
        let mut reverted = 0usize;
        Self::locked(executor, &mut |session| {
            let applied = Self::applied_names(session)?;
            for m in migrations.iter().rev() {
                if reverted >= steps {
                    break;
                }
                let name = m.name();
                if !applied.contains(name) {
                    continue;
                }
                #[cfg(feature = "log")]
                log::info!("Reverting migration: {}", name);
                Self::atomic(session, m.transactional(), &mut |tx| {
                    m.down(tx)?;
                    tx.execute(LEDGER_DELETE, &[&name])?;
                    Ok(())
                })?;
                reverted += 1;
                #[cfg(feature = "log")]
                log::info!("Successfully reverted: {}", name);
            }
            Ok(())
        })?;
        Ok(reverted)
    }
}

/// Declares a database index to be created during schema sync or migrations.
///
/// `name` and `columns` are identifiers (they are quoted when the index is
/// created), not SQL expressions.
pub struct Index {
    pub name: &'static str,
    pub columns: &'static [&'static str],
    pub unique: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MockExecutor, OrmError, mock_row};

    struct M(&'static str, bool);
    impl Migration for M {
        fn name(&self) -> &'static str {
            self.0
        }
        fn up(&self, exec: &mut dyn Executor) -> OrmResult<()> {
            if self.1 {
                return Err(OrmError::ModelError("boom".into()));
            }
            exec.execute(&format!("-- up {}", self.0), &[])?;
            Ok(())
        }
        fn down(&self, exec: &mut dyn Executor) -> OrmResult<()> {
            exec.execute(&format!("-- down {}", self.0), &[])?;
            Ok(())
        }
    }

    fn statements(mock: &MockExecutor) -> Vec<String> {
        mock.executed_queries
            .iter()
            .map(|(s, _)| s.trim().lines().next().unwrap_or("").trim().to_string())
            .collect()
    }

    #[test]
    fn test_up_locks_and_wraps_each_migration() {
        let mut mock = MockExecutor::new();
        mock.push_result(vec![mock_row!("name" => "001")]); // ledger
        let (a, b) = (M("001", false), M("002", false));
        MigrationManager::up(&mut mock, &[&a, &b]).unwrap();
        assert_eq!(
            statements(&mock),
            vec![
                "SELECT pg_advisory_lock($1)",
                "CREATE TABLE IF NOT EXISTS __chopin_migrations (",
                "SELECT name FROM __chopin_migrations",
                "BEGIN",
                "-- up 002",
                LEDGER_INSERT,
                "COMMIT",
                "SELECT pg_advisory_unlock($1)",
            ]
        );
    }

    #[test]
    fn test_failed_migration_rolls_back_and_unlocks() {
        let mut mock = MockExecutor::new();
        let bad = M("001", true);
        assert!(MigrationManager::up(&mut mock, &[&bad]).is_err());
        let s = statements(&mock);
        assert!(s.contains(&"ROLLBACK".to_string()));
        assert!(!s.contains(&LEDGER_INSERT.to_string()));
        assert_eq!(s.last().unwrap(), "SELECT pg_advisory_unlock($1)");
    }

    #[test]
    fn test_down_steps_reverts_only_n() {
        let mut mock = MockExecutor::new();
        mock.push_result(vec![
            mock_row!("name" => "001"),
            mock_row!("name" => "002"),
            mock_row!("name" => "003"),
        ]);
        let (a, b, c) = (M("001", false), M("002", false), M("003", false));
        let n = MigrationManager::down_steps(&mut mock, &[&a, &b, &c], 2).unwrap();
        assert_eq!(n, 2);
        let s = statements(&mock);
        assert!(s.contains(&"-- down 003".to_string()));
        assert!(s.contains(&"-- down 002".to_string()));
        assert!(!s.contains(&"-- down 001".to_string()));
    }
}
