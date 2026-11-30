//! `chopin migrate` — plain-SQL schema migrations.
//!
//! # Layout
//!
//! The canonical layout — written by `chopin migrate generate` and by every
//! `chopin generate …` command — is one directory per migration:
//!
//! ```text
//! migrations/
//!   20260101120000_create_users/
//!     up.sql
//!     down.sql
//! ```
//!
//! The legacy flat layout is still read so existing projects keep working:
//!
//! ```text
//! migrations/
//!   20260101120000_create_users.up.sql
//!   20260101120000_create_users.down.sql
//! ```
//!
//! In both layouts the migration's identity (the name recorded in the
//! `chopin_orm_migrations` ledger) is `<version>_<name>`, so a project can
//! move a migration from one layout to the other without re-applying it.
//!
//! Migrations are applied in order of their numeric version prefix (UTC
//! `YYYYMMDDHHMMSS` timestamps for generated migrations), then by name.
//!
//! # Execution
//!
//! Every migration file is sent with the simple-query protocol, so a file may
//! contain any number of statements. Each migration runs in its own
//! transaction together with its ledger update, and the whole
//! `migrate up` / `migrate down` run holds a PostgreSQL advisory lock so that
//! concurrent runs (e.g. several instances deploying at once) serialise.
use anyhow::{Context as _, Result, bail};
use chopin_pg::{PgConfig, PgConnection};
use chrono::{NaiveDateTime, Timelike, Utc};
use colored::*;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Ledger table recording applied migrations (unchanged from earlier releases).
const LEDGER_TABLE: &str = "chopin_orm_migrations";

/// Key for the session-level advisory lock held during `migrate up/down`
/// (the ASCII bytes of "chopinmg").
const LOCK_KEY: i64 = 0x6368_6f70_696e_6d67;

/// Format of the version prefix of generated migrations (always UTC).
const VERSION_FORMAT: &str = "%Y%m%d%H%M%S";

/// Socket I/O timeout used while migrating. Long DDL (index builds, table
/// rewrites) and waiting for the advisory lock must not trip the driver's
/// short default timeout.
const MIGRATION_IO_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// A migration found on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationFiles {
    /// `<version>_<name>` — the key stored in the ledger.
    pub name: String,
    /// Path of the `up` SQL file.
    pub up: PathBuf,
    /// Path of the `down` SQL file, if present.
    pub down: Option<PathBuf>,
}

pub fn run_migration_command(project_dir: &Path, command: crate::MigrateCommands) -> Result<()> {
    // `generate` only writes files: it must work without a database.
    if let crate::MigrateCommands::Generate { name } = &command {
        return generate_migration(project_dir, name);
    }

    let migrations_dir = project_dir.join("migrations");
    let cfg = crate::config::ChopinConfig::load(project_dir)?;
    let pg_config = PgConfig::from_url(&cfg.database.url)
        .map_err(|e| anyhow::anyhow!("invalid database URL: {e}"))?;
    let mut conn = PgConnection::connect(&pg_config).map_err(|e| {
        anyhow::anyhow!(
            "could not connect to {}: {e}",
            crate::check::mask_url(&cfg.database.url)
        )
    })?;
    conn.set_io_timeout(MIGRATION_IO_TIMEOUT);

    match command {
        crate::MigrateCommands::Status => show_status(&migrations_dir, &mut conn),
        crate::MigrateCommands::Up => {
            if !migrations_dir.is_dir() {
                bail!(
                    "Migrations directory not found: {}",
                    migrations_dir.display()
                );
            }
            let migrations = discover(&migrations_dir)?;
            let applied = with_lock(&mut conn, |conn| run_up(conn, &migrations))?;
            if applied.is_empty() {
                println!("{} No pending migrations.", "✓".green());
            } else {
                println!(
                    "{} Successfully applied {} migration(s).",
                    "✓".green(),
                    applied.len()
                );
            }
            Ok(())
        }
        crate::MigrateCommands::Down { steps } => {
            let migrations = if migrations_dir.is_dir() {
                discover(&migrations_dir)?
            } else {
                Vec::new()
            };
            let rolled_back = with_lock(&mut conn, |conn| run_down(conn, &migrations, steps))?;
            if rolled_back.is_empty() {
                println!("{} No migrations to roll back.", "ℹ".blue());
            } else {
                println!(
                    "{} Successfully rolled back {} migration(s).",
                    "✓".green(),
                    rolled_back.len()
                );
            }
            Ok(())
        }
        crate::MigrateCommands::Generate { .. } => unreachable!("handled above"),
    }
}

// ─── Discovery ──────────────────────────────────────────────────────────────

/// List all migrations under `migrations_dir` (both layouts), in apply order.
pub fn discover(migrations_dir: &Path) -> Result<Vec<MigrationFiles>> {
    let mut found: Vec<MigrationFiles> = Vec::new();
    let mut flat_downs: HashSet<String> = HashSet::new();

    let entries = fs::read_dir(migrations_dir)
        .with_context(|| format!("reading {}", migrations_dir.display()))?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if file_name.starts_with('.') {
            continue;
        }

        if path.is_dir() {
            let up = path.join("up.sql");
            if !up.is_file() {
                bail!(
                    "migration directory {} has no up.sql",
                    path.strip_prefix(migrations_dir).unwrap_or(&path).display()
                );
            }
            let down = path.join("down.sql");
            found.push(MigrationFiles {
                name: file_name.to_string(),
                up,
                down: down.is_file().then_some(down),
            });
        } else if let Some(name) = file_name.strip_suffix(".up.sql") {
            let down = migrations_dir.join(format!("{name}.down.sql"));
            found.push(MigrationFiles {
                name: name.to_string(),
                up: path.clone(),
                down: down.is_file().then_some(down),
            });
        } else if let Some(name) = file_name.strip_suffix(".down.sql") {
            flat_downs.insert(name.to_string());
        }
    }

    // The same migration in both layouts would be applied twice.
    let mut seen = HashSet::new();
    for m in &found {
        if !seen.insert(m.name.as_str()) {
            bail!(
                "migration '{}' exists both as a directory and as flat .up.sql/.down.sql files; keep only one",
                m.name
            );
        }
    }
    for down_only in flat_downs {
        if !seen.contains(down_only.as_str()) {
            eprintln!(
                "{} {}.down.sql has no matching {}.up.sql — ignored",
                "⚠".yellow(),
                down_only,
                down_only
            );
        }
    }

    found.sort_by(|a, b| sort_key(&a.name).cmp(&sort_key(&b.name)));
    Ok(found)
}

/// Apply order: migrations with a numeric version prefix first (by numeric
/// value, so `2_x` < `10_x`), then by full name.
fn sort_key(name: &str) -> (bool, u128, &str) {
    match version_prefix(name) {
        Some(digits) => (false, digits.parse().unwrap_or(u128::MAX), name),
        None => (true, 0, name),
    }
}

/// The leading run of ASCII digits of a migration name, if any.
fn version_prefix(name: &str) -> Option<&str> {
    let end = name
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(name.len());
    (end > 0).then(|| &name[..end])
}

// ─── Generation ─────────────────────────────────────────────────────────────

/// Validate the descriptive part of a migration name (`create_users`).
fn validate_migration_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("migration name must not be empty");
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        bail!(
            "invalid migration name '{name}': use only ASCII letters, digits and '_' (e.g. create_users)"
        );
    }
    Ok(())
}

/// Create `migrations/<UTC timestamp>_<name>/` and return `(full_name, dir)`.
///
/// The timestamp is strictly greater than that of every existing migration,
/// so migrations generated in quick succession (or under clock skew) are
/// applied in the order they were generated.
pub fn create_migration_dir(project_dir: &Path, name: &str) -> Result<(String, PathBuf)> {
    validate_migration_name(name)?;
    let migrations_dir = project_dir.join("migrations");
    fs::create_dir_all(&migrations_dir)?;

    let now = Utc::now()
        .naive_utc()
        .with_nanosecond(0)
        .expect("0 is a valid nanosecond");
    let mut version = match latest_timestamp(&migrations_dir)? {
        Some(latest) if latest >= now => latest + chrono::Duration::seconds(1),
        _ => now,
    };

    loop {
        let full_name = format!("{}_{}", version.format(VERSION_FORMAT), name);
        let dir = migrations_dir.join(&full_name);
        match fs::create_dir(&dir) {
            Ok(()) => return Ok((full_name, dir)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                version += chrono::Duration::seconds(1);
            }
            Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
        }
    }
}

/// Newest `YYYYMMDDHHMMSS` version prefix among existing migrations.
fn latest_timestamp(migrations_dir: &Path) -> Result<Option<NaiveDateTime>> {
    let mut latest = None;
    for entry in fs::read_dir(migrations_dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(prefix) = version_prefix(name) else {
            continue;
        };
        if prefix.len() != 14 {
            continue;
        }
        if let Ok(ts) = NaiveDateTime::parse_from_str(prefix, VERSION_FORMAT)
            && latest.is_none_or(|l| ts > l)
        {
            latest = Some(ts);
        }
    }
    Ok(latest)
}

fn generate_migration(project_dir: &Path, name: &str) -> Result<()> {
    let (full_name, dir) = create_migration_dir(project_dir, name)?;
    fs::write(dir.join("up.sql"), "-- Write your UP migration here\n")?;
    fs::write(dir.join("down.sql"), "-- Write your DOWN migration here\n")?;

    println!("{} Generated migration {}:", "✨".bold(), full_name.cyan());
    println!("  - migrations/{full_name}/up.sql");
    println!("  - migrations/{full_name}/down.sql");
    Ok(())
}

// ─── Database side ──────────────────────────────────────────────────────────

/// Run `f` while holding the migration advisory lock.
fn with_lock<T>(
    conn: &mut PgConnection,
    f: impl FnOnce(&mut PgConnection) -> Result<T>,
) -> Result<T> {
    let acquired = conn
        .query_simple(&format!("SELECT pg_try_advisory_lock({LOCK_KEY})"))
        .context("acquiring migration lock")?
        .first()
        .and_then(|row| row.get_bool(0).ok().flatten())
        .unwrap_or(false);
    if !acquired {
        println!(
            "{} Another migration run holds the lock — waiting…",
            "⏳".bold()
        );
        conn.query_simple(&format!("SELECT pg_advisory_lock({LOCK_KEY})"))
            .context("acquiring migration lock")?;
    }

    let result = f(conn);

    // Session-level lock: released explicitly here, and in any case when the
    // connection closes.
    let _ = conn.query_simple(&format!("SELECT pg_advisory_unlock({LOCK_KEY})"));
    result
}

fn ensure_ledger(conn: &mut PgConnection) -> Result<()> {
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {LEDGER_TABLE} (
            id SERIAL PRIMARY KEY,
            name TEXT NOT NULL UNIQUE,
            applied_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )"
    ))
    .context("creating migration ledger table")?;
    Ok(())
}

fn ledger_exists(conn: &mut PgConnection) -> Result<bool> {
    let rows = conn.query_simple(&format!("SELECT to_regclass('{LEDGER_TABLE}') IS NOT NULL"))?;
    Ok(rows
        .first()
        .and_then(|row| row.get_bool(0).ok().flatten())
        .unwrap_or(false))
}

/// Applied migration names, in the order they were applied.
fn applied_migrations(conn: &mut PgConnection) -> Result<Vec<String>> {
    let rows = conn.query_simple(&format!("SELECT name FROM {LEDGER_TABLE} ORDER BY id ASC"))?;
    rows.iter()
        .map(|row| {
            row.get_str(0)?
                .map(str::to_owned)
                .ok_or_else(|| anyhow::anyhow!("NULL migration name in {LEDGER_TABLE}"))
        })
        .collect()
}

/// Execute `sql` (any number of statements) and the ledger update in a
/// single transaction.
fn run_in_transaction(
    conn: &mut PgConnection,
    sql: &str,
    ledger_sql: &str,
    name: &str,
) -> Result<()> {
    conn.begin()?;
    let result = conn
        .execute_batch(sql)
        .and_then(|_| conn.execute(ledger_sql, &[&name]));
    match result {
        Ok(_) => {
            conn.commit()?;
            Ok(())
        }
        Err(e) => {
            let _ = conn.rollback();
            Err(e.into())
        }
    }
}

fn run_up(conn: &mut PgConnection, migrations: &[MigrationFiles]) -> Result<Vec<String>> {
    ensure_ledger(conn)?;
    let applied: HashSet<String> = applied_migrations(conn)?.into_iter().collect();

    let mut done = Vec::new();
    for m in migrations.iter().filter(|m| !applied.contains(&m.name)) {
        println!("{} Applying migration: {}", "↑".green(), m.name);
        let sql =
            fs::read_to_string(&m.up).with_context(|| format!("reading {}", m.up.display()))?;
        run_in_transaction(
            conn,
            &sql,
            &format!("INSERT INTO {LEDGER_TABLE} (name) VALUES ($1)"),
            &m.name,
        )
        .with_context(|| format!("failed to apply migration {}", m.name))?;
        done.push(m.name.clone());
    }
    Ok(done)
}

fn run_down(
    conn: &mut PgConnection,
    migrations: &[MigrationFiles],
    steps: u32,
) -> Result<Vec<String>> {
    ensure_ledger(conn)?;
    let applied = applied_migrations(conn)?;
    let targets: Vec<&String> = applied.iter().rev().take(steps as usize).collect();

    // Resolve every down file before touching the database, so a missing file
    // does not leave a half-finished rollback behind.
    let mut plan = Vec::with_capacity(targets.len());
    for name in targets {
        let Some(m) = migrations.iter().find(|m| &m.name == name) else {
            bail!("applied migration {name} not found in migrations/ — cannot roll it back");
        };
        let Some(down) = &m.down else {
            bail!("no down migration for {name} (expected migrations/{name}/down.sql)");
        };
        plan.push((name.clone(), down.clone()));
    }

    let mut done = Vec::new();
    for (name, down) in plan {
        println!("{} Rolling back migration: {}", "↓".red(), name);
        let sql =
            fs::read_to_string(&down).with_context(|| format!("reading {}", down.display()))?;
        run_in_transaction(
            conn,
            &sql,
            &format!("DELETE FROM {LEDGER_TABLE} WHERE name = $1"),
            &name,
        )
        .with_context(|| format!("failed to roll back migration {name}"))?;
        done.push(name);
    }
    Ok(done)
}

fn show_status(migrations_dir: &Path, conn: &mut PgConnection) -> Result<()> {
    let applied = if ledger_exists(conn)? {
        applied_migrations(conn)?
    } else {
        Vec::new()
    };
    let migrations = if migrations_dir.is_dir() {
        discover(migrations_dir)?
    } else {
        println!("{} No migrations directory found.", "ℹ".blue());
        Vec::new()
    };

    println!("{} Migration Status:", "📊".bold());
    let applied_set: HashSet<&str> = applied.iter().map(String::as_str).collect();
    for m in &migrations {
        let status = if applied_set.contains(m.name.as_str()) {
            "Applied".green()
        } else {
            "Pending".yellow()
        };
        println!("  - {:<50} [{}]", m.name, status);
    }
    let on_disk: HashSet<&str> = migrations.iter().map(|m| m.name.as_str()).collect();
    for name in applied.iter().filter(|n| !on_disk.contains(n.as_str())) {
        println!("  - {:<50} [{}]", name, "Applied, file missing".red());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, content: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn discovers_directory_and_flat_layouts_in_version_order() {
        let dir = tempfile::tempdir().unwrap();
        let m = dir.path();
        write(&m.join("20260102000000_b/up.sql"), "SELECT 1;");
        write(&m.join("20260102000000_b/down.sql"), "SELECT 1;");
        write(&m.join("20260101000000_a.up.sql"), "SELECT 1;");
        write(&m.join("20260101000000_a.down.sql"), "SELECT 1;");
        write(&m.join("20260103000000_c/up.sql"), "SELECT 1;");
        write(&m.join("README.md"), "not a migration");

        let found = discover(m).unwrap();
        let names: Vec<_> = found.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            ["20260101000000_a", "20260102000000_b", "20260103000000_c"]
        );
        assert_eq!(found[0].down, Some(m.join("20260101000000_a.down.sql")));
        assert_eq!(found[1].up, m.join("20260102000000_b/up.sql"));
        assert_eq!(found[2].down, None);
    }

    #[test]
    fn orders_by_numeric_version_not_lexically() {
        let dir = tempfile::tempdir().unwrap();
        let m = dir.path();
        write(&m.join("10_ten/up.sql"), "");
        write(&m.join("2_two/up.sql"), "");
        write(&m.join("unversioned/up.sql"), "");
        let names: Vec<_> = discover(m).unwrap().into_iter().map(|f| f.name).collect();
        assert_eq!(names, ["2_two", "10_ten", "unversioned"]);
    }

    #[test]
    fn rejects_directory_without_up_sql() {
        let dir = tempfile::tempdir().unwrap();
        write(&dir.path().join("20260101000000_x/down.sql"), "");
        assert!(discover(dir.path()).is_err());
    }

    #[test]
    fn rejects_same_migration_in_both_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let m = dir.path();
        write(&m.join("20260101000000_x/up.sql"), "");
        write(&m.join("20260101000000_x.up.sql"), "");
        assert!(discover(m).is_err());
    }

    #[test]
    fn generate_writes_directory_layout_without_database() {
        let dir = tempfile::tempdir().unwrap();
        // No Chopin.toml, no DATABASE_URL needed: generate never connects.
        run_migration_command(
            dir.path(),
            crate::MigrateCommands::Generate {
                name: "add_posts".into(),
            },
        )
        .unwrap();
        let found = discover(&dir.path().join("migrations")).unwrap();
        assert_eq!(found.len(), 1);
        assert!(found[0].name.ends_with("_add_posts"));
        let version = version_prefix(&found[0].name).unwrap();
        assert_eq!(version.len(), 14);
        assert!(found[0].up.ends_with("up.sql"));
        assert!(found[0].down.as_ref().unwrap().ends_with("down.sql"));
    }

    #[test]
    fn generated_versions_are_strictly_increasing() {
        let dir = tempfile::tempdir().unwrap();
        // An existing migration "from the future" must still sort first.
        write(
            &dir.path().join("migrations/29990101000000_future/up.sql"),
            "",
        );
        let (a, a_dir) = create_migration_dir(dir.path(), "first").unwrap();
        write(&a_dir.join("up.sql"), "");
        let (b, b_dir) = create_migration_dir(dir.path(), "second").unwrap();
        write(&b_dir.join("up.sql"), "");
        assert_eq!(a, "29990101000001_first");
        assert_eq!(b, "29990101000002_second");
        let names: Vec<_> = discover(&dir.path().join("migrations"))
            .unwrap()
            .into_iter()
            .map(|m| m.name)
            .collect();
        assert_eq!(
            names,
            [
                "29990101000000_future",
                "29990101000001_first",
                "29990101000002_second"
            ]
        );
    }

    #[test]
    fn generated_versions_use_utc() {
        let dir = tempfile::tempdir().unwrap();
        let before = Utc::now().naive_utc() - chrono::Duration::seconds(1);
        let (name, _) = create_migration_dir(dir.path(), "x").unwrap();
        let after = Utc::now().naive_utc() + chrono::Duration::seconds(1);
        let ts =
            NaiveDateTime::parse_from_str(version_prefix(&name).unwrap(), VERSION_FORMAT).unwrap();
        assert!(ts >= before && ts <= after, "{ts} not within UTC now");
    }

    #[test]
    fn rejects_bad_migration_names() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["", "../evil", "a/b", "has space", "dot.name"] {
            assert!(
                create_migration_dir(dir.path(), bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }
}
