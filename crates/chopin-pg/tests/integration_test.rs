//! Integration tests for chopin-pg against a real PostgreSQL instance.
//!
//! **Prerequisites**: a PostgreSQL server reachable with the settings below
//! (each overridable through an environment variable):
//!   - host:     `PG_HOST`     (default `localhost`)
//!   - port:     `PG_PORT`     (default `5432`)
//!   - user:     `PG_USER`     (default `chopin`)
//!   - password: `PG_PASSWORD` (default `chopin`)
//!   - the user must have CREATEDB privilege
//!
//! If the connection cannot be established every test is **silently skipped**
//! (the test passes without doing anything). This makes CI without a DB still
//! green.
//!
//! Each test creates its own uniquely-named database (chopin_it_<pid>_<n>),
//! runs, then drops the database automatically via RAII. Tests are isolated
//! and can run in parallel without conflict.

use chopin_pg::{PgConfig, PgConnection, PgError, PgPool, PgPoolConfig, PgResult, PgValue};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

// ─── Connection settings ──────────────────────────────────────────────────────

/// Connection config for `database`, built from the `PG_HOST`, `PG_PORT`,
/// `PG_USER` and `PG_PASSWORD` environment variables (defaults: `localhost`,
/// `5432`, `chopin`, `chopin`).  Every test connects through this helper.
fn pg_config(database: &str) -> PgConfig {
    fn env_or(name: &str, default: &str) -> String {
        std::env::var(name)
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| default.to_string())
    }
    let host = env_or("PG_HOST", "localhost");
    let port_str = env_or("PG_PORT", "5432");
    let port: u16 = port_str
        .parse()
        .unwrap_or_else(|_| panic!("PG_PORT must be a port number, got {:?}", port_str));
    let user = env_or("PG_USER", "chopin");
    let password = env_or("PG_PASSWORD", "chopin");
    PgConfig::new(&host, port, &user, &password, database)
}

// ─── TestDb — RAII isolated test database ─────────────────────────────────────

static TEST_COUNTER: AtomicU32 = AtomicU32::new(0);

const ADMIN_DB: &str = "postgres";

/// Admin connection config — connects to `postgres` DB so we can CREATE/DROP DBs.
fn admin_cfg() -> PgConfig {
    pg_config(ADMIN_DB)
}

/// Per-test database guard.
/// On drop the database is automatically deleted.
struct TestDb {
    name: String,
    pub conn: PgConnection,
}

impl TestDb {
    /// Try to open a fresh isolated test database.
    /// Returns `None` if PostgreSQL is not reachable — the caller should
    /// `return` immediately to skip the test.
    fn open() -> Option<Self> {
        let mut admin = PgConnection::connect(&admin_cfg()).ok()?;

        let n = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("chopin_it_{}_{}", std::process::id(), n);

        // Drop any leftovers from a previous crashed run
        let _ = admin.execute_batch(&format!("DROP DATABASE IF EXISTS \"{}\"", name));
        admin
            .execute_batch(&format!("CREATE DATABASE \"{}\"", name))
            .ok()?;

        let test_cfg = pg_config(&name);
        let conn = PgConnection::connect(&test_cfg).ok()?;

        Some(TestDb { name, conn })
    }

    /// Short-hand: open DB then immediately run setup SQL.
    fn with_schema(ddl: &str) -> Option<Self> {
        let mut db = Self::open()?;
        db.conn.execute_batch(ddl).ok()?;
        Some(db)
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        // Re-connect to admin DB to drop the test DB.
        // Ignore errors — best-effort cleanup.
        if let Ok(mut admin) = PgConnection::connect(&admin_cfg()) {
            let _ = admin.execute_batch(&format!("DROP DATABASE IF EXISTS \"{}\"", self.name));
        }
    }
}

// ─── Helpers ──────────────────────────────────────────────────────────────────

/// Create the standard `items` table used by most tests.
const ITEMS_DDL: &str = "
    CREATE TABLE items (
        id    SERIAL PRIMARY KEY,
        name  TEXT    NOT NULL,
        score INT     NOT NULL DEFAULT 0,
        active BOOLEAN NOT NULL DEFAULT TRUE
    );
";

// ─────────────────────────────────────────────────────────────────────────────
//  Phase 8.4 — Basic queries
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_connect_and_ping() {
    let Some(mut db) = TestDb::open() else { return };
    let rows = db.conn.query("SELECT 1 AS n", &[]).unwrap();
    assert_eq!(rows.len(), 1);
    let n: i32 = rows[0].get_typed(0).unwrap();
    assert_eq!(n, 1);
}

#[test]
fn test_select_integer_types() {
    let Some(mut db) = TestDb::open() else { return };
    let rows = db
        .conn
        .query(
            "SELECT $1::int2, $2::int4, $3::int8",
            &[&42i16, &1000i32, &9_000_000_000i64],
        )
        .unwrap();
    let v0: i16 = rows[0].get_typed(0).unwrap();
    let v1: i32 = rows[0].get_typed(1).unwrap();
    let v2: i64 = rows[0].get_typed(2).unwrap();
    assert_eq!(v0, 42);
    assert_eq!(v1, 1_000);
    assert_eq!(v2, 9_000_000_000);
}

#[test]
fn test_select_float_types() {
    let Some(mut db) = TestDb::open() else { return };
    let rows = db
        .conn
        .query("SELECT $1::float4, $2::float8", &[&1.5f32, &2.5f64])
        .unwrap();
    let f4: f32 = rows[0].get_typed(0).unwrap();
    let f8: f64 = rows[0].get_typed(1).unwrap();
    assert!((f4 - 1.5).abs() < 1e-6);
    assert!((f8 - 2.5).abs() < 1e-12);
}

#[test]
fn test_select_text_and_bool() {
    let Some(mut db) = TestDb::open() else { return };
    let rows = db
        .conn
        .query(
            "SELECT $1::text, $2::boolean, $3::boolean",
            &[&"hello", &true, &false],
        )
        .unwrap();
    let s: String = rows[0].get_typed(0).unwrap();
    let b1: bool = rows[0].get_typed(1).unwrap();
    let b2: bool = rows[0].get_typed(2).unwrap();
    assert_eq!(s, "hello");
    assert!(b1);
    assert!(!b2);
}

#[test]
fn test_insert_and_select_round_trip() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };

    db.conn
        .execute(
            "INSERT INTO items (name, score) VALUES ($1, $2)",
            &[&"alpha", &99i32],
        )
        .unwrap();

    let rows = db
        .conn
        .query("SELECT name, score FROM items WHERE name = $1", &[&"alpha"])
        .unwrap();

    assert_eq!(rows.len(), 1);
    let name: String = rows[0].get_typed(0).unwrap();
    let score: i32 = rows[0].get_typed(1).unwrap();
    assert_eq!(name, "alpha");
    assert_eq!(score, 99);
}

#[test]
fn test_affected_rows_insert_update_delete() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };

    let inserted = db
        .conn
        .execute(
            "INSERT INTO items (name, score) VALUES ('a', 1), ('b', 2), ('c', 3)",
            &[],
        )
        .unwrap();
    assert_eq!(inserted, 3);

    let updated = db
        .conn
        .execute("UPDATE items SET score = score + 10 WHERE score < 3", &[])
        .unwrap();
    assert_eq!(updated, 2);

    let deleted = db
        .conn
        .execute("DELETE FROM items WHERE name = 'c'", &[])
        .unwrap();
    assert_eq!(deleted, 1);
}

#[test]
fn test_query_one_returns_row() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };

    db.conn
        .execute(
            "INSERT INTO items (name, score) VALUES ($1, $2)",
            &[&"solo", &7i32],
        )
        .unwrap();

    let row = db
        .conn
        .query_one("SELECT name FROM items WHERE name = $1", &[&"solo"])
        .unwrap();

    let name: String = row.get_typed(0).unwrap();
    assert_eq!(name, "solo");
}

#[test]
fn test_query_one_missing_row_returns_error() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };
    let result = db
        .conn
        .query_one("SELECT id FROM items WHERE id = 9999", &[]);
    assert!(result.is_err(), "query_one on empty result should Err");
}

#[test]
fn test_execute_batch_multiple_statements() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };

    db.conn
        .execute_batch(
            "INSERT INTO items (name, score) VALUES ('x', 1);
             INSERT INTO items (name, score) VALUES ('y', 2);
             INSERT INTO items (name, score) VALUES ('z', 3);",
        )
        .unwrap();

    let rows = db.conn.query("SELECT count(*) FROM items", &[]).unwrap();
    let count: i64 = rows[0].get_typed(0).unwrap();
    assert_eq!(count, 3);
}

#[test]
fn test_null_parameter_and_result() {
    let Some(mut db) = TestDb::open() else { return };
    let null: Option<i32> = None;
    let rows = db.conn.query("SELECT $1::int4 IS NULL", &[&null]).unwrap();
    let is_null: bool = rows[0].get_typed(0).unwrap();
    assert!(is_null);
}

#[test]
fn test_query_simple_returns_rows() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };

    db.conn
        .execute("INSERT INTO items (name) VALUES ('simple')", &[])
        .unwrap();

    let rows = db.conn.query_simple("SELECT name FROM items").unwrap();
    assert!(!rows.is_empty());
}

#[test]
fn test_multiple_result_rows_ordered() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };

    db.conn
        .execute_batch("INSERT INTO items (name, score) VALUES ('a', 10), ('b', 20), ('c', 15);")
        .unwrap();

    let rows = db
        .conn
        .query("SELECT name FROM items ORDER BY score ASC", &[])
        .unwrap();

    assert_eq!(rows.len(), 3);
    let n0: String = rows[0].get_typed(0).unwrap();
    let n2: String = rows[2].get_typed(0).unwrap();
    assert_eq!(n0, "a");
    assert_eq!(n2, "b");
}

// ─────────────────────────────────────────────────────────────────────────────
//  Phase 8.5 — Connection Pool
// ─────────────────────────────────────────────────────────────────────────────

/// Return a PgPool backed by the given TestDb's database name.
fn make_pool(db_name: &str, max_size: usize) -> PgPool {
    let cfg = pg_config(db_name);
    PgPool::new(cfg, max_size)
}

#[test]
fn test_pool_basic_checkout_and_return() {
    let Some(db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };
    let mut pool = make_pool(&db.name, 3);

    {
        let mut guard = pool.get().unwrap();
        guard
            .execute("INSERT INTO items (name) VALUES ('pool_row')", &[])
            .unwrap();
    } // guard drops → connection returned to pool

    assert_eq!(
        pool.idle_connections(),
        1,
        "connection should be back in pool"
    );
}

#[test]
fn test_pool_stats_track_checkouts() {
    let Some(db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };
    let mut pool = make_pool(&db.name, 5);

    // SAFETY: single-threaded; guards dropped before pool.
    let _g1: chopin_pg::ConnectionGuard<'static> =
        unsafe { std::mem::transmute(pool.get().unwrap()) };
    let _g2: chopin_pg::ConnectionGuard<'static> =
        unsafe { std::mem::transmute(pool.get().unwrap()) };

    assert_eq!(pool.active_connections(), 2);
    drop(_g1);
    assert_eq!(pool.active_connections(), 1);
    drop(_g2);
    assert_eq!(pool.active_connections(), 0);
    assert_eq!(pool.idle_connections(), 2);
}

#[test]
fn test_pool_try_get_exhausted_returns_error() {
    let Some(db) = TestDb::open() else { return };
    let mut pool = make_pool(&db.name, 1);

    // Exhaust pool (unsafe transmute to allow calling try_get while guard alive)
    // SAFETY: single-threaded; `_guard1` dropped before `pool`.
    let _guard1: chopin_pg::ConnectionGuard<'static> =
        unsafe { std::mem::transmute(pool.get().unwrap()) };
    // Pool is exhausted
    let result = pool.try_get();
    drop(_guard1);
    assert!(
        result.is_err(),
        "try_get on exhausted pool should return an error"
    );
}

#[test]
fn test_pool_get_timeout_when_exhausted() {
    let Some(db) = TestDb::open() else { return };

    let cfg = pg_config(&db.name);
    let pool_cfg = PgPoolConfig::new()
        .max_size(1)
        .checkout_timeout(Duration::from_millis(50));
    let mut pool = PgPool::connect_with_config(cfg, pool_cfg).unwrap();

    // SAFETY: single-threaded test; `pool` outlives `held`; raw-pointer return
    // in ConnectionGuard::drop remains valid because `held` drops before `pool`
    // (reverse declaration order).  We transmute only to silence the lifetime
    // annotation so we can call `pool.get()` a second time.
    let held: chopin_pg::ConnectionGuard<'static> =
        unsafe { std::mem::transmute(pool.get().unwrap()) };
    let start = std::time::Instant::now();
    let result = pool.get(); // should time out
    let elapsed = start.elapsed();
    drop(held); // return connection before pool is destroyed

    assert!(result.is_err(), "get() should time out");
    assert!(
        elapsed >= Duration::from_millis(40),
        "should have waited ~50 ms"
    );
}

#[test]
fn test_pool_reap_removes_idle_connections() {
    let Some(db) = TestDb::open() else { return };
    let cfg = pg_config(&db.name);
    let pool_cfg = PgPoolConfig::new()
        .max_size(3)
        .min_size(0)
        .idle_timeout(Duration::from_millis(1)); // expire immediately
    let mut pool = PgPool::connect_with_config(cfg, pool_cfg).unwrap();

    {
        let _g = pool.get().unwrap(); // create 1 connection, return immediately
    }
    assert_eq!(pool.idle_connections(), 1);

    std::thread::sleep(Duration::from_millis(100)); // let idle_timeout pass
    pool.reap();
    assert_eq!(pool.idle_connections(), 0);
}

#[test]
fn test_pool_multiple_sequential_queries() {
    let Some(db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };
    let mut pool = make_pool(&db.name, 2);

    for i in 0..5 {
        let mut g = pool.get().unwrap();
        g.execute(
            "INSERT INTO items (name, score) VALUES ($1, $2)",
            &[&format!("row{}", i), &i],
        )
        .unwrap();
    }

    let mut g = pool.get().unwrap();
    let rows = g.query("SELECT count(*) FROM items", &[]).unwrap();
    let count: i64 = rows[0].get_typed(0).unwrap();
    assert_eq!(count, 5);
}

// ─────────────────────────────────────────────────────────────────────────────
//  Phase 8.6 — COPY protocol
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_copy_in_write_data_finish() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };

    // COPY IN via write_data (raw CSV bytes)
    let mut writer = db
        .conn
        .copy_in("COPY items (name, score) FROM STDIN WITH (FORMAT CSV)")
        .unwrap();

    writer.write_data(b"copyA,100\n").unwrap();
    writer.write_data(b"copyB,200\n").unwrap();
    let rows_copied = writer.finish().unwrap();
    assert_eq!(rows_copied, 2);

    let rows = db.conn.query("SELECT count(*) FROM items", &[]).unwrap();
    let count: i64 = rows[0].get_typed(0).unwrap();
    assert_eq!(count, 2);
}

#[test]
fn test_copy_in_write_row_helper() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };

    let mut writer = db
        .conn
        .copy_in("COPY items (name, score) FROM STDIN WITH (FORMAT TEXT, DELIMITER '\t')")
        .unwrap();

    writer.write_row(&["row1", "10"]).unwrap();
    writer.write_row(&["row2", "20"]).unwrap();
    writer.write_row(&["row3", "30"]).unwrap();
    let rows_copied = writer.finish().unwrap();
    assert_eq!(rows_copied, 3);

    let rows = db.conn.query("SELECT count(*) FROM items", &[]).unwrap();
    let total: i64 = rows[0].get_typed(0).unwrap();
    assert_eq!(total, 3);
}

#[test]
fn test_copy_out_read_all() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };

    db.conn
        .execute_batch("INSERT INTO items (name, score) VALUES ('out1', 1), ('out2', 2);")
        .unwrap();

    let mut reader = db
        .conn
        .copy_out("COPY (SELECT name, score FROM items ORDER BY score) TO STDOUT WITH (FORMAT CSV)")
        .unwrap();

    let data = reader.read_all().unwrap();
    let text = String::from_utf8(data).unwrap();
    assert!(text.contains("out1"), "CSV should contain out1: {}", text);
    assert!(text.contains("out2"), "CSV should contain out2: {}", text);
    assert!(text.lines().count() >= 2);
}

#[test]
fn test_copy_out_read_data_chunks() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };

    db.conn
        .execute("INSERT INTO items (name, score) VALUES ('chunk', 42)", &[])
        .unwrap();

    let mut reader = db
        .conn
        .copy_out("COPY items (name, score) TO STDOUT WITH (FORMAT TEXT)")
        .unwrap();

    let mut all = Vec::new();
    while let Some(chunk) = reader.read_data().unwrap() {
        all.extend_from_slice(&chunk);
    }
    let s = String::from_utf8(all).unwrap();
    assert!(s.contains("chunk"), "expected 'chunk' in output: {}", s);
}

#[test]
fn test_copy_in_fail_aborts_transaction() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };

    let mut writer = db
        .conn
        .copy_in("COPY items (name, score) FROM STDIN WITH (FORMAT CSV)")
        .unwrap();

    writer.write_data(b"partial,1\n").ok();
    let _ = writer.fail("test abort"); // CopyFail — server should abort

    // Connection should be usable again after recovering the error
    let _ = db.conn.query_simple("ROLLBACK");
    let rows = db.conn.query("SELECT count(*) FROM items", &[]).unwrap();
    let count: i64 = rows[0].get_typed(0).unwrap();
    // Row should NOT be committed (copy was aborted)
    assert_eq!(count, 0, "aborted COPY should insert 0 rows");
}

// ─────────────────────────────────────────────────────────────────────────────
//  Phase 8.7 — LISTEN / NOTIFY
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_listen_then_notify_same_connection() {
    let Some(mut db) = TestDb::open() else { return };

    db.conn.listen("test_channel").unwrap();
    db.conn.notify("test_channel", "hello").unwrap();

    // After notify, poll the socket to receive the notification
    // (notify on the same connection triggers immediate receipt during next query)
    let _ = db.conn.query_simple("SELECT 1");
    let notifications = db.conn.drain_notifications();
    assert!(
        notifications.iter().any(|n| n.channel == "test_channel"),
        "should receive notification on test_channel"
    );
}

#[test]
fn test_notify_carries_payload() {
    let Some(mut db) = TestDb::open() else { return };

    db.conn.listen("payload_channel").unwrap();
    db.conn.notify("payload_channel", "my_payload").unwrap();

    let _ = db.conn.query_simple("SELECT 1");
    let notifications = db.conn.drain_notifications();
    assert!(
        notifications
            .iter()
            .any(|n| n.channel == "payload_channel" && n.payload == "my_payload"),
        "notification should carry the payload"
    );
}

#[test]
fn test_listen_two_channels() {
    let Some(mut db) = TestDb::open() else { return };

    db.conn.listen("chan_a").unwrap();
    db.conn.listen("chan_b").unwrap();
    db.conn.notify("chan_a", "msg_a").unwrap();
    db.conn.notify("chan_b", "msg_b").unwrap();

    let _ = db.conn.query_simple("SELECT 1");
    let notifications = db.conn.drain_notifications();

    assert!(
        notifications.iter().any(|n| n.channel == "chan_a"),
        "chan_a notification missing"
    );
    assert!(
        notifications.iter().any(|n| n.channel == "chan_b"),
        "chan_b notification missing"
    );
}

#[test]
fn test_unlisten_stops_notifications() {
    let Some(mut db) = TestDb::open() else { return };

    db.conn.listen("unsub_channel").unwrap();
    db.conn.unlisten("unsub_channel").unwrap();
    db.conn.notify("unsub_channel", "ignored").unwrap();

    let _ = db.conn.query_simple("SELECT 1");
    let notifications = db.conn.drain_notifications();
    let received = notifications.iter().any(|n| n.channel == "unsub_channel");
    assert!(!received, "should not receive notifications after unlisten");
}

#[test]
fn test_has_notifications_and_count() {
    let Some(mut db) = TestDb::open() else { return };

    assert!(!db.conn.has_notifications());
    assert_eq!(db.conn.notification_count(), 0);

    db.conn.listen("count_channel").unwrap();
    db.conn.notify("count_channel", "1").unwrap();
    db.conn.notify("count_channel", "2").unwrap();

    let _ = db.conn.query_simple("SELECT 1");
    assert!(db.conn.has_notifications());
    assert_eq!(db.conn.notification_count(), 2);

    db.conn.drain_notifications();
    assert!(!db.conn.has_notifications());
}

// ─────────────────────────────────────────────────────────────────────────────
//  Phase 8.8 — Transactions
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_begin_commit_visible() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };

    db.conn.begin().unwrap();
    db.conn
        .execute(
            "INSERT INTO items (name, score) VALUES ('committed', 1)",
            &[],
        )
        .unwrap();
    db.conn.commit().unwrap();

    let rows = db.conn.query("SELECT count(*) FROM items", &[]).unwrap();
    let count: i64 = rows[0].get_typed(0).unwrap();
    assert_eq!(count, 1, "committed row should be visible");
}

#[test]
fn test_begin_rollback_not_visible() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };

    db.conn.begin().unwrap();
    db.conn
        .execute(
            "INSERT INTO items (name, score) VALUES ('rolled_back', 99)",
            &[],
        )
        .unwrap();
    db.conn.rollback().unwrap();

    let rows = db.conn.query("SELECT count(*) FROM items", &[]).unwrap();
    let count: i64 = rows[0].get_typed(0).unwrap();
    assert_eq!(count, 0, "rolled back row should not be visible");
}

#[test]
fn test_transaction_closure_commits_on_ok() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };

    db.conn
        .transaction(|tx| {
            tx.execute(
                "INSERT INTO items (name, score) VALUES ('closure_ok', 5)",
                &[],
            )?;
            Ok(())
        })
        .unwrap();

    let rows = db.conn.query("SELECT count(*) FROM items", &[]).unwrap();
    let count: i64 = rows[0].get_typed(0).unwrap();
    assert_eq!(count, 1);
}

#[test]
fn test_transaction_closure_rolls_back_on_err() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };

    let result = db.conn.transaction(|tx| {
        tx.execute(
            "INSERT INTO items (name, score) VALUES ('will_rollback', 5)",
            &[],
        )?;
        // Force an error — this triggers automatic rollback
        tx.execute("SELECT 1/0", &[])?;
        Ok(())
    });
    assert!(result.is_err(), "division by zero should propagate as Err");

    let rows = db.conn.query("SELECT count(*) FROM items", &[]).unwrap();
    let count: i64 = rows[0].get_typed(0).unwrap();
    assert_eq!(count, 0, "row should be rolled back after error");
}

#[test]
fn test_savepoint_partial_rollback() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };

    db.conn.begin().unwrap();

    db.conn
        .execute(
            "INSERT INTO items (name, score) VALUES ('before_sp', 1)",
            &[],
        )
        .unwrap();

    db.conn.savepoint("sp1").unwrap();

    db.conn
        .execute(
            "INSERT INTO items (name, score) VALUES ('after_sp', 2)",
            &[],
        )
        .unwrap();

    // Roll back to savepoint — only 'after_sp' is lost
    db.conn.rollback_to("sp1").unwrap();

    db.conn.commit().unwrap();

    let rows = db
        .conn
        .query("SELECT name FROM items ORDER BY id", &[])
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "only the row before the savepoint should remain"
    );
    let name: String = rows[0].get_typed(0).unwrap();
    assert_eq!(name, "before_sp");
}

#[test]
fn test_nested_transaction_via_savepoint() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };

    let result: PgResult<()> = db.conn.transaction(|outer| {
        outer.execute("INSERT INTO items (name, score) VALUES ('outer', 1)", &[])?;

        // Nested transaction: creates auto-savepoint
        let inner_result: PgResult<()> = outer.transaction(|inner| {
            inner.execute("INSERT INTO items (name, score) VALUES ('inner', 2)", &[])?;
            // fail the inner transaction
            inner.execute("SELECT 1/0", &[])?;
            Ok(())
        });
        assert!(inner_result.is_err());

        // outer transaction continues — only 'outer' row committed
        Ok(())
    });
    assert!(result.is_ok());

    let rows = db
        .conn
        .query("SELECT name FROM items ORDER BY id", &[])
        .unwrap();
    assert_eq!(rows.len(), 1, "only outer row should survive");
    let name: String = rows[0].get_typed(0).unwrap();
    assert_eq!(name, "outer");
}

// ─────────────────────────────────────────────────────────────────────────────
//  Phase 8.9 — Error conditions
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn test_bad_sql_returns_error() {
    let Some(mut db) = TestDb::open() else { return };
    let result = db.conn.query("THIS IS NOT SQL;", &[]);
    assert!(result.is_err(), "invalid SQL should return Err");
}

#[test]
fn test_wrong_type_cast_returns_error() {
    let Some(mut db) = TestDb::open() else { return };
    let result = db.conn.query("SELECT 'not_a_number'::integer", &[]);
    assert!(result.is_err(), "invalid cast should return Err");
}

#[test]
fn test_unique_constraint_violation() {
    let Some(mut db) = TestDb::with_schema("CREATE TABLE uniqs (id INT PRIMARY KEY, val TEXT);")
    else {
        return;
    };

    db.conn
        .execute("INSERT INTO uniqs (id, val) VALUES (1, 'a')", &[])
        .unwrap();

    let result = db
        .conn
        .execute("INSERT INTO uniqs (id, val) VALUES (1, 'b')", &[]);
    assert!(result.is_err(), "duplicate key should return Err");
}

#[test]
fn test_not_null_constraint_violation() {
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };
    let result = db
        .conn
        .execute("INSERT INTO items (name, score) VALUES (NULL, 1)", &[]);
    assert!(result.is_err(), "NOT NULL violation should return Err");
}

#[test]
fn test_foreign_key_violation() {
    let Some(mut db) = TestDb::with_schema(
        "CREATE TABLE parents (id INT PRIMARY KEY);
         CREATE TABLE children (id INT PRIMARY KEY, parent_id INT REFERENCES parents(id));",
    ) else {
        return;
    };

    let result = db
        .conn
        .execute("INSERT INTO children (id, parent_id) VALUES (1, 999)", &[]);
    assert!(result.is_err(), "FK violation should return Err");
}

#[test]
fn test_error_is_server_variant() {
    let Some(mut db) = TestDb::open() else { return };
    let err = db
        .conn
        .query("SELECT bad_column FROM nonexistent_table", &[])
        .unwrap_err();
    assert!(
        matches!(err, PgError::Server { .. }),
        "should return PgError::Server, got: {:?}",
        err
    );
}

#[test]
fn test_error_classification_permanent() {
    let Some(mut db) = TestDb::open() else { return };
    let err = db.conn.query("BROKEN SQL;", &[]).unwrap_err();
    // Syntax errors should be classified as Permanent (not Transient)
    assert_eq!(
        err.classify(),
        chopin_pg::ErrorClass::Permanent,
        "syntax error should be Permanent, got: {:?}",
        err.classify()
    );
}

#[test]
fn test_connection_is_still_usable_after_error() {
    let Some(mut db) = TestDb::open() else { return };

    // First query: errors
    let _ = db.conn.query("SELECT 1/0", &[]);

    // Reset transaction state
    let _ = db.conn.query_simple("ROLLBACK");

    // Second query: should succeed
    let rows = db.conn.query("SELECT 42", &[]).unwrap();
    let v: i32 = rows[0].get_typed(0).unwrap();
    assert_eq!(
        v, 42,
        "connection should be reusable after error + rollback"
    );
}

#[test]
fn test_is_alive_returns_true_for_healthy_conn() {
    let Some(mut db) = TestDb::open() else { return };
    assert!(db.conn.is_alive(), "fresh connection should be alive");
}

#[test]
fn test_transaction_status_after_begin() {
    let Some(mut db) = TestDb::open() else { return };
    use chopin_pg::protocol::TransactionStatus;

    assert_eq!(db.conn.transaction_status(), TransactionStatus::Idle);
    db.conn.begin().unwrap();
    assert_eq!(
        db.conn.transaction_status(),
        TransactionStatus::InTransaction
    );
    db.conn.rollback().unwrap();
    assert_eq!(db.conn.transaction_status(), TransactionStatus::Idle);
}

// ─────────────────────────────────────────────────────────────────────────────
//  Regression — protocol desync, pool hygiene, large messages
// ─────────────────────────────────────────────────────────────────────────────

/// A single-connection pool on `db_name`, so consecutive checkouts get the
/// same physical connection unless the pool discarded it.
fn single_conn_pool(db_name: &str) -> PgPool {
    PgPool::connect_with_config(
        pg_config(db_name),
        PgPoolConfig::new().max_size(1).min_size(1),
    )
    .unwrap()
}

/// First column of the first row as text (works for simple and extended
/// queries).
fn first_text(rows: &[chopin_pg::Row]) -> String {
    rows[0].get_typed::<String>(0).unwrap()
}

#[test]
fn test_regression_timeout_then_next_pooled_user_gets_own_rows() {
    let Some(db) = TestDb::open() else { return };
    let mut pool = single_conn_pool(&db.name);

    {
        let mut g = pool.get().unwrap();
        g.set_io_timeout(Duration::from_millis(100));
        let r = g.query("SELECT 'USER1_SECRET'::text, pg_sleep(0.3)::text", &[]);
        assert!(
            matches!(r, Err(PgError::Timeout)),
            "expected Timeout, got {:?}",
            r.map(|rows| rows.len())
        );
        assert!(
            g.is_broken(),
            "a timeout mid-response must mark the connection broken"
        );
    }
    // Let user1's query finish server-side so its rows are on the wire.
    std::thread::sleep(Duration::from_millis(400));

    {
        let mut g = pool.get().unwrap();
        let rows = g.query_simple("SELECT 'USER2'::text").unwrap();
        assert_eq!(first_text(&rows), "USER2");
        let rows = g.query("SELECT 'USER2_EXT'::text", &[]).unwrap();
        assert_eq!(first_text(&rows), "USER2_EXT");
        assert_eq!(g.io_timeout(), Duration::from_secs(5));
    }
    assert!(pool.stats().total_connections_closed >= 1);
}

#[test]
fn test_regression_timeout_on_raw_connection_never_returns_stale_rows() {
    let Some(mut db) = TestDb::open() else { return };
    db.conn.set_io_timeout(Duration::from_millis(100));
    let r = db
        .conn
        .query("SELECT 'SLOW'::text, pg_sleep(0.3)::text", &[]);
    assert!(matches!(r, Err(PgError::Timeout)));
    db.conn.set_io_timeout(Duration::from_secs(5));
    std::thread::sleep(Duration::from_millis(400));

    // Either a clean error or our own row — never the previous query's.
    for (sql, want) in [
        ("SELECT 'FAST'::text", "FAST"),
        ("SELECT 'FAST2'::text", "FAST2"),
    ] {
        match db.conn.query(sql, &[]) {
            Ok(rows) => assert_eq!(first_text(&rows), want),
            Err(e) => assert!(db.conn.is_broken(), "unexpected error {:?}", e),
        }
    }
}

#[test]
fn test_regression_pool_rolls_back_open_transaction() {
    let Some(db) = TestDb::with_schema("CREATE TABLE tx_leak (x INT);") else {
        return;
    };
    let mut pool = single_conn_pool(&db.name);

    let pid = {
        let mut g = pool.get().unwrap();
        g.begin().unwrap();
        g.execute("INSERT INTO tx_leak VALUES (1)", &[]).unwrap();
        g.query_simple("SELECT txid_current()").unwrap();
        g.process_id()
        // guard dropped with the transaction still open
    };

    let mut g = pool.get().unwrap();
    assert_eq!(g.process_id(), pid, "connection should have been reused");
    assert_eq!(
        g.transaction_status(),
        chopin_pg::protocol::TransactionStatus::Idle
    );
    let rows = g
        .query_simple("SELECT txid_current_if_assigned()::text")
        .unwrap();
    assert!(
        rows[0].get_str(0).unwrap().is_none(),
        "the previous user's transaction must not be visible"
    );
    let rows = g.query("SELECT count(*) FROM tx_leak", &[]).unwrap();
    let n: i64 = rows[0].get_typed(0).unwrap();
    assert_eq!(n, 0, "the abandoned transaction must have been rolled back");
}

#[test]
fn test_regression_pool_rolls_back_failed_transaction() {
    let Some(db) = TestDb::open() else { return };
    let mut pool = single_conn_pool(&db.name);

    {
        let mut g = pool.get().unwrap();
        g.set_io_timeout(Duration::from_millis(1234));
        g.begin().unwrap();
        assert!(g.query_simple("SELECT 1/0").is_err());
        assert_eq!(
            g.transaction_status(),
            chopin_pg::protocol::TransactionStatus::Failed
        );
    }

    let mut g = pool.get().unwrap();
    assert_eq!(
        g.transaction_status(),
        chopin_pg::protocol::TransactionStatus::Idle
    );
    assert_eq!(
        g.io_timeout(),
        Duration::from_secs(5),
        "a per-checkout io_timeout must not leak to the next user"
    );
    let rows = g.query("SELECT 1::int4", &[]).unwrap();
    let v: i32 = rows[0].get_typed(0).unwrap();
    assert_eq!(v, 1);
}

#[test]
fn test_regression_copy_in_missing_table_keeps_connection_in_sync() {
    let Some(mut db) = TestDb::open() else { return };

    let err = db
        .conn
        .copy_in("COPY no_such_table_xyz FROM STDIN")
        .map(|_| ())
        .unwrap_err();
    assert_eq!(err.sql_state(), Some("42P01"), "got {:?}", err);
    assert!(!db.conn.is_broken());
    assert!(!db.conn.is_in_flight());

    let rows = db.conn.query_simple("SELECT 'A'::text").unwrap();
    assert_eq!(first_text(&rows), "A");
    let rows = db.conn.query("SELECT 'B'::text", &[]).unwrap();
    assert_eq!(first_text(&rows), "B");

    let err = db
        .conn
        .copy_out("COPY (SELECT * FROM no_such_table_xyz) TO STDOUT")
        .map(|_| ())
        .unwrap_err();
    assert_eq!(err.sql_state(), Some("42P01"), "got {:?}", err);
    let rows = db.conn.query("SELECT 'C'::text", &[]).unwrap();
    assert_eq!(first_text(&rows), "C");
}

#[test]
fn test_regression_copy_in_finish_error_keeps_connection_in_sync() {
    let Some(mut db) = TestDb::with_schema("CREATE TABLE cw (id INT PRIMARY KEY);") else {
        return;
    };

    let mut w = db.conn.copy_in("COPY cw FROM STDIN").unwrap();
    w.write_row(&["1"]).unwrap();
    w.write_row(&["1"]).unwrap();
    let err = w.finish().unwrap_err();
    assert_eq!(err.sql_state(), Some("23505"), "got {:?}", err);

    let rows = db.conn.query("SELECT 'A'::text", &[]).unwrap();
    assert_eq!(first_text(&rows), "A");
    let rows = db.conn.query("SELECT count(*) FROM cw", &[]).unwrap();
    let n: i64 = rows[0].get_typed(0).unwrap();
    assert_eq!(n, 0);
}

#[test]
fn test_regression_copy_writer_dropped_without_finish() {
    let Some(mut db) = TestDb::with_schema("CREATE TABLE cw2 (id INT);") else {
        return;
    };

    {
        let mut w = db.conn.copy_in("COPY cw2 FROM STDIN").unwrap();
        w.write_row(&["1"]).unwrap();
        // dropped (e.g. an early `?` return) without finish()
    }

    // Either resynchronised and usable, or broken — never out of sync.
    if db.conn.is_broken() {
        assert!(db.conn.query("SELECT 'A'::text", &[]).is_err());
        return;
    }
    assert!(!db.conn.is_in_flight());
    for want in ["A", "B", "C"] {
        let rows = db
            .conn
            .query(&format!("SELECT '{}'::text", want), &[])
            .unwrap();
        assert_eq!(first_text(&rows), want);
    }
    let rows = db.conn.query("SELECT count(*) FROM cw2", &[]).unwrap();
    let n: i64 = rows[0].get_typed(0).unwrap();
    assert_eq!(n, 0, "an aborted COPY must not insert rows");
}

#[test]
fn test_regression_pool_copy_writer_dropped_without_finish() {
    let Some(db) = TestDb::with_schema("CREATE TABLE cw3 (id INT);") else {
        return;
    };
    let mut pool = single_conn_pool(&db.name);

    {
        let mut g = pool.get().unwrap();
        let mut w = g.copy_in("COPY cw3 FROM STDIN").unwrap();
        w.write_row(&["1"]).unwrap();
    }

    for i in 0..3 {
        let mut g = pool.get().unwrap();
        let rows = g.query("SELECT $1::int4", &[&i]).unwrap();
        let v: i32 = rows[0].get_typed(0).unwrap();
        assert_eq!(v, i);
        assert!(!g.is_broken());
    }
}

#[test]
fn test_regression_copy_reader_dropped_early_or_failing() {
    let Some(mut db) = TestDb::open() else { return };

    {
        let mut rd = db
            .conn
            .copy_out("COPY (SELECT g FROM generate_series(1, 5000) g) TO STDOUT")
            .unwrap();
        let first = rd.read_data().unwrap().unwrap();
        assert_eq!(first, b"1\n");
        // dropped before the end of the output
    }
    assert!(!db.conn.is_broken());
    let rows = db.conn.query_simple("SELECT 'A'::text").unwrap();
    assert_eq!(first_text(&rows), "A");

    {
        let mut rd = db
            .conn
            .copy_out("COPY (SELECT 1/(g-3) FROM generate_series(1, 5) g) TO STDOUT")
            .unwrap();
        let err = rd.read_all().unwrap_err();
        assert_eq!(err.sql_state(), Some("22012"), "got {:?}", err);
    }
    let rows = db.conn.query("SELECT 'B'::text", &[]).unwrap();
    assert_eq!(first_text(&rows), "B");
}

#[test]
fn test_regression_copy_from_stdin_through_query_apis_does_not_hang() {
    let Some(mut db) = TestDb::with_schema("CREATE TABLE sq (i INT);") else {
        return;
    };
    db.conn.set_io_timeout(Duration::from_secs(2));

    let start = std::time::Instant::now();
    assert!(db.conn.execute_batch("COPY sq FROM STDIN").is_err());
    assert!(db.conn.query("COPY sq FROM STDIN", &[]).is_err());
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "COPY must be aborted, not time out"
    );
    assert!(!db.conn.is_broken());

    let rows = db.conn.query_simple("SELECT 'A'::text").unwrap();
    assert_eq!(first_text(&rows), "A");
    let rows = db.conn.query("SELECT 'B'::text", &[]).unwrap();
    assert_eq!(first_text(&rows), "B");
}

#[test]
fn test_regression_copy_in_after_statement_eviction() {
    let Some(mut db) = TestDb::with_schema("CREATE TABLE ev (i INT);") else {
        return;
    };
    db.conn.set_statement_cache_capacity(1);
    db.conn.set_io_timeout(Duration::from_secs(2));
    db.conn.query("SELECT 1::int4", &[]).unwrap();
    db.conn.query("SELECT 2::int4", &[]).unwrap(); // evicts → Close('S')

    let start = std::time::Instant::now();
    let mut w = db.conn.copy_in("COPY ev FROM STDIN").unwrap();
    w.write_row(&["7"]).unwrap();
    assert_eq!(w.finish().unwrap(), 1);
    assert!(start.elapsed() < Duration::from_secs(1));

    let rows = db.conn.query("SELECT sum(i)::int4 FROM ev", &[]).unwrap();
    let v: i32 = rows[0].get_typed(0).unwrap();
    assert_eq!(v, 7);
}

#[test]
fn test_regression_pipeline_and_cursor_errors_keep_connection_in_sync() {
    let Some(mut db) = TestDb::open() else { return };

    let p: &[(&str, &[&dyn chopin_pg::ToSql])] = &[
        ("SELECT 1::int4", &[]),
        ("SELECT 1/0", &[]),
        ("SELECT 3::int4", &[]),
    ];
    assert!(db.conn.pipeline(p).is_err());
    let rows = db.conn.query("SELECT 'A'::text", &[]).unwrap();
    assert_eq!(first_text(&rows), "A");

    {
        let mut cur = db
            .conn
            .query_cursor("SELECT 1/(g-3) FROM generate_series(1, 10) g", &[], 1)
            .unwrap();
        let mut saw_error = false;
        for _ in 0..4 {
            if cur.fetch().is_err() {
                saw_error = true;
                break;
            }
        }
        assert!(saw_error);
    }
    let rows = db.conn.query("SELECT 'B'::text", &[]).unwrap();
    assert_eq!(first_text(&rows), "B");

    {
        let mut cur = db
            .conn
            .query_cursor("SELECT g FROM generate_series(1, 10) g", &[], 2)
            .unwrap();
        assert_eq!(cur.fetch().unwrap().len(), 2);
        // dropped with the portal still open
    }
    assert!(!db.conn.is_in_flight());
    let rows = db.conn.query("SELECT 'C'::text", &[]).unwrap();
    assert_eq!(first_text(&rows), "C");
}

#[test]
fn test_regression_large_params_and_sql_round_trip() {
    let Some(mut db) = TestDb::open() else { return };

    let big_text = "x".repeat(100_000);
    let big_bytes: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();

    // Extended protocol: 100 KB text and 100 KB bytea parameters.
    let rows = db
        .conn
        .query(
            "SELECT $1::text, length($1::text)::int4, $2::bytea, length($2::bytea)::int4",
            &[&big_text, &big_bytes],
        )
        .unwrap();
    assert_eq!(rows[0].get_typed::<String>(0).unwrap(), big_text);
    assert_eq!(rows[0].get_typed::<i32>(1).unwrap(), 100_000);
    assert_eq!(rows[0].get_typed::<Vec<u8>>(2).unwrap(), big_bytes);
    assert_eq!(rows[0].get_typed::<i32>(3).unwrap(), 100_000);

    // Many large parameters in one Bind message.
    let parts: Vec<String> = (0..8).map(|i| format!("{}", i).repeat(70_000)).collect();
    let params: Vec<&dyn chopin_pg::ToSql> =
        parts.iter().map(|s| s as &dyn chopin_pg::ToSql).collect();
    let rows = db
        .conn
        .query(
            "SELECT length($1::text||$2::text||$3::text||$4::text||$5::text||$6::text||$7::text||$8::text)::int4",
            &params,
        )
        .unwrap();
    assert_eq!(rows[0].get_typed::<i32>(0).unwrap(), 8 * 70_000);

    // ~200 KB SQL string via the simple and extended protocols.
    let literal = "y".repeat(200_000);
    let big_sql = format!("SELECT '{}'::text AS v", literal);
    let rows = db.conn.query_simple(&big_sql).unwrap();
    assert_eq!(first_text(&rows), literal);
    let rows = db.conn.query(&big_sql, &[]).unwrap();
    assert_eq!(first_text(&rows), literal);
    db.conn
        .execute_batch(&format!(
            "CREATE TEMP TABLE big (v TEXT); INSERT INTO big VALUES ('{}');",
            literal
        ))
        .unwrap();
    let rows = db
        .conn
        .query("SELECT length(v)::int4 FROM big", &[])
        .unwrap();
    assert_eq!(rows[0].get_typed::<i32>(0).unwrap(), 200_000);

    // Pipeline with large SQL and large parameters.
    let p: &[(&str, &[&dyn chopin_pg::ToSql])] = &[
        ("SELECT length($1::text)::int4", &[&big_text]),
        ("SELECT length($1::bytea)::int4", &[&big_bytes]),
        (big_sql.as_str(), &[]),
    ];
    let results = db.conn.pipeline(p).unwrap();
    assert_eq!(results[0][0].get_typed::<i32>(0).unwrap(), 100_000);
    assert_eq!(results[1][0].get_typed::<i32>(0).unwrap(), 100_000);
    assert_eq!(first_text(&results[2]), literal);

    // Cursor with a large parameter.
    {
        let mut cur = db
            .conn
            .query_cursor(
                "SELECT length($1::text)::int4 FROM generate_series(1, 3)",
                &[&big_text],
                2,
            )
            .unwrap();
        let batch = cur.fetch().unwrap();
        assert_eq!(batch[0].get_typed::<i32>(0).unwrap(), 100_000);
    }

    // Large COPY chunk.
    db.conn
        .execute_batch("CREATE TEMP TABLE big_copy (v TEXT);")
        .unwrap();
    let mut w = db.conn.copy_in("COPY big_copy FROM STDIN").unwrap();
    w.write_data(format!("{}\n", literal).as_bytes()).unwrap();
    assert_eq!(w.finish().unwrap(), 1);

    // The connection is still perfectly in sync.
    let rows = db.conn.query("SELECT 'done'::text", &[]).unwrap();
    assert_eq!(first_text(&rows), "done");
}

#[test]
fn test_regression_too_many_params_is_an_error_not_a_panic() {
    let Some(mut db) = TestDb::open() else { return };
    let values: Vec<i32> = (0..70_000).collect();
    let params: Vec<&dyn chopin_pg::ToSql> =
        values.iter().map(|v| v as &dyn chopin_pg::ToSql).collect();
    let err = db.conn.query("SELECT $1::int4", &params).unwrap_err();
    assert!(matches!(err, PgError::Protocol(_)), "got {:?}", err);
    assert!(!db.conn.is_broken());
    let rows = db.conn.query("SELECT 'ok'::text", &[]).unwrap();
    assert_eq!(first_text(&rows), "ok");
}

/// A fake server that completes the startup handshake (no authentication)
/// and then answers the first query with a message whose length field is 0.
#[test]
fn test_regression_malformed_message_length_is_an_error_not_a_panic() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn msg(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut v = vec![tag];
        v.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
        v.extend_from_slice(body);
        v
    }
    fn read_msg(s: &mut std::net::TcpStream, tagged: bool) -> Vec<u8> {
        let mut tag = [0u8; 1];
        if tagged {
            s.read_exact(&mut tag).unwrap();
        }
        let mut len = [0u8; 4];
        s.read_exact(&mut len).unwrap();
        let mut body = vec![0u8; u32::from_be_bytes(len) as usize - 4];
        s.read_exact(&mut body).unwrap();
        body
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        // With the `tls` feature the client first sends an SSLRequest
        // (sslmode=prefer): refuse it, then read the real StartupMessage.
        if read_msg(&mut s, false) == 80877103i32.to_be_bytes() {
            s.write_all(b"N").unwrap();
            read_msg(&mut s, false);
        }
        s.write_all(&msg(b'R', &0i32.to_be_bytes())).unwrap(); // AuthenticationOk
        s.write_all(&msg(b'K', &[0, 0, 0, 1, 0, 0, 0, 2])).unwrap();
        s.write_all(&msg(b'Z', b"I")).unwrap();
        read_msg(&mut s, true); // the client's Query
        s.write_all(&[b'C', 0, 0, 0, 0]).unwrap(); // length 0 < 4: invalid
        std::thread::sleep(Duration::from_millis(200));
    });

    let cfg = PgConfig::new("127.0.0.1", port, "u", "p", "db");
    let mut conn = PgConnection::connect(&cfg).unwrap();
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        conn.query_simple("SELECT 1").map(|rows| rows.len())
    }));
    let res = res.expect("a malformed message must not panic");
    assert!(matches!(res, Err(PgError::Protocol(_))), "got {:?}", res);
    assert!(conn.is_broken());
    assert!(matches!(
        conn.query_simple("SELECT 1"),
        Err(PgError::ConnectionClosed)
    ));
    drop(conn);
    server.join().unwrap();
}

// ─────────────────────────────────────────────────────────────────────────────
//  Regression — NUMERIC decoding, SQL injection, SCRAM, failed COMMIT,
//  stale statement cache, auth error classification
// ─────────────────────────────────────────────────────────────────────────────

/// NUMERIC values decoded from the binary wire format must be exactly the
/// server's own text rendering (`v::text`).
#[test]
fn test_regression_numeric_binary_decoding_matches_server_text() {
    let Some(mut db) = TestDb::open() else { return };

    let literals = [
        "0",
        "0.0",
        "0.000",
        "1",
        "-1",
        "42",
        "9999",
        "10000",
        "-10000",
        "100000000",
        "123456789012",
        "0.0001",
        "-0.0001",
        "0.00001",
        "0.00000001",
        "0.000000000123",
        "1e-20",
        "-1e-20",
        "0.00012300",
        "-0.00012300",
        "123456789.000100",
        "0.10",
        "1.5",
        "99999999.99999999",
        "12345678901234567890.12345678901234567890",
        "3.14159265358979323846264338327950288419716939937510",
        "1e100",
        "-1e-100",
        "NaN",
        "Infinity",
        "-Infinity",
        // weight = i16::MAX (131072 digits before the point)
        "1e131071",
        "-9.999e131071",
        // largest display scale (16383)
        "1e-16383",
    ];

    let mut server_texts = Vec::new();
    for lit in literals {
        let rows = db
            .conn
            .query("SELECT $1::text::numeric::text, $1::text::numeric", &[&lit])
            .unwrap();
        let text: String = rows[0].get_typed(0).unwrap();
        let binary: String = rows[0].get_typed(1).unwrap();
        assert_eq!(binary, text, "binary NUMERIC decode of {}", lit);
        server_texts.push(text);
    }

    // Server-computed values across a wide range of weights and scales.
    let rows = db
        .conn
        .query(
            "SELECT v::text, v FROM (
                 SELECT m * power(10::numeric, e) AS v
                 FROM generate_series(-130, 130, 3) AS e,
                      (VALUES (1::numeric), (-1.5), (123.456789), (0.000123), (7)) AS t(m)
                 UNION ALL SELECT 1::numeric / 3
                 UNION ALL SELECT -2::numeric / 7000000
                 UNION ALL SELECT sqrt(2::numeric)
                 UNION ALL SELECT round(1e-30::numeric, 35)
             ) s",
            &[],
        )
        .unwrap();
    assert!(rows.len() > 400);
    for row in &rows {
        let text: String = row.get_typed(0).unwrap();
        let binary: String = row.get_typed(1).unwrap();
        assert_eq!(binary, text);
    }

    // NUMERIC[] elements go through the same decoder.
    let rows = db
        .conn
        .query(
            "SELECT ARRAY['0.00000001', '-1e-20', '10000', 'NaN']::numeric[]",
            &[],
        )
        .unwrap();
    assert_eq!(
        rows[0].get(0).unwrap(),
        PgValue::Array(vec![
            PgValue::Numeric("0.00000001".to_string()),
            PgValue::Numeric("-0.00000000000000000001".to_string()),
            PgValue::Numeric("10000".to_string()),
            PgValue::Numeric("NaN".to_string()),
        ])
    );

    // Encoder side: NUMERIC parameters are sent in text format, which the
    // server parses exactly.
    for text in &server_texts {
        let value = PgValue::Numeric(text.clone());
        let rows = db
            .conn
            .query("SELECT $1::numeric::text, $1::numeric", &[&value])
            .unwrap();
        assert_eq!(&rows[0].get_typed::<String>(0).unwrap(), text);
        assert_eq!(&rows[0].get_typed::<String>(1).unwrap(), text);
    }
}

#[cfg(feature = "decimal")]
#[test]
fn test_regression_rust_decimal_parameters_round_trip() {
    use std::str::FromStr;
    let Some(mut db) = TestDb::open() else { return };
    for s in [
        "0.00000001",
        "-0.0000000000000000000000000001",
        "79228162514264337593543950335",
        "123456789.000100",
        "0.0001",
    ] {
        let d = rust_decimal::Decimal::from_str(s).unwrap();
        let rows = db
            .conn
            .query("SELECT $1::numeric::text, $1::numeric", &[&d])
            .unwrap();
        assert_eq!(rows[0].get_typed::<String>(0).unwrap(), d.to_string());
        assert_eq!(rows[0].get_typed::<String>(1).unwrap(), d.to_string());
    }
}

/// `true` if a table named `name` exists in the current database.
fn table_exists(conn: &mut PgConnection, name: &str) -> bool {
    let rows = conn
        .query(
            "SELECT count(*) FROM pg_class WHERE relname = $1 AND relkind = 'r'",
            &[&name],
        )
        .unwrap();
    rows[0].get_typed::<i64>(0).unwrap() > 0
}

#[test]
fn test_regression_notify_listen_savepoint_injection_is_inert() {
    let Some(mut db) = TestDb::open() else { return };

    // Payload injection (previously executed as SQL by NOTIFY ch, '<payload>').
    let payload = "x'; CREATE TABLE injected_payload(i int); --";
    db.conn.listen("inj_chan").unwrap();
    db.conn.notify("inj_chan", payload).unwrap();
    db.conn.query_simple("SELECT 1").unwrap();
    let got = db.conn.drain_notifications();
    assert!(
        got.iter()
            .any(|n| n.channel == "inj_chan" && n.payload == payload),
        "payload must arrive verbatim: {:?}",
        got
    );
    assert!(!table_exists(&mut db.conn, "injected_payload"));

    // Channel-name injection through LISTEN / NOTIFY / UNLISTEN.
    let channel = "c\"; CREATE TABLE injected_channel(i int); --";
    db.conn.listen(channel).unwrap();
    db.conn.notify(channel, "p").unwrap();
    db.conn.query_simple("SELECT 1").unwrap();
    let got = db.conn.drain_notifications();
    assert!(
        got.iter().any(|n| n.channel == channel && n.payload == "p"),
        "{:?}",
        got
    );
    db.conn.unlisten(channel).unwrap();
    assert!(!table_exists(&mut db.conn, "injected_channel"));

    // Savepoint-name injection.
    let sp = "sp\"; CREATE TABLE injected_savepoint(i int); --";
    db.conn.begin().unwrap();
    db.conn.savepoint(sp).unwrap();
    db.conn.rollback_to(sp).unwrap();
    db.conn.release_savepoint(sp).unwrap();
    db.conn.commit().unwrap();
    assert!(!table_exists(&mut db.conn, "injected_savepoint"));

    // Identifiers with NUL bytes (or empty ones) are rejected client-side;
    // the connection stays usable.
    assert!(db.conn.listen("a\0b").is_err());
    assert!(db.conn.savepoint("").is_err());
    assert!(!db.conn.is_broken());
    assert_eq!(chopin_pg::quote_ident("a\"b").unwrap(), "\"a\"\"b\"");
    let rows = db.conn.query("SELECT 'ok'::text", &[]).unwrap();
    assert_eq!(first_text(&rows), "ok");
}

/// LISTEN on one connection, NOTIFY from another, receive — for channel
/// names with mixed case, spaces, quotes and other odd characters.
#[test]
fn test_regression_listen_notify_odd_channel_names_end_to_end() {
    let Some(db) = TestDb::open() else { return };
    let mut listener = PgConnection::connect(&pg_config(&db.name)).unwrap();
    let mut notifier = PgConnection::connect(&pg_config(&db.name)).unwrap();

    let channels = [
        "lower",
        "MixedCase",
        "with space",
        "dash-and.dot",
        "quote\"inside",
        "a\"\"b",
        "o'brien",
        "semi;colon --",
        "ünïcödé",
        "*",
        "select",
    ];
    for ch in channels {
        listener.listen(ch).unwrap();
    }
    for (i, ch) in channels.iter().enumerate() {
        notifier
            .notify(ch, &format!("payload {} '\"; --", i))
            .unwrap();
    }
    // A raw-SQL NOTIFY with an unquoted (lower-case) name still reaches
    // listen() on that name.
    notifier
        .execute_batch("NOTIFY lower, 'from raw sql'")
        .unwrap();

    let mut got: Vec<chopin_pg::Notification> = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while got.len() < channels.len() + 1 && std::time::Instant::now() < deadline {
        match listener.poll_notification().unwrap() {
            Some(n) => got.push(n),
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    for (i, ch) in channels.iter().enumerate() {
        let expected = format!("payload {} '\"; --", i);
        assert!(
            got.iter()
                .any(|n| n.channel == *ch && n.payload == expected),
            "missing notification on {:?}; got {:?}",
            ch,
            got
        );
    }
    assert!(
        got.iter()
            .any(|n| n.channel == "lower" && n.payload == "from raw sql")
    );

    // UNLISTEN of an odd name works too.
    listener.unlisten("MixedCase").unwrap();
    notifier.notify("MixedCase", "after unlisten").unwrap();
    notifier.notify("with space", "still listening").unwrap();
    let mut later = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while later.is_empty() && std::time::Instant::now() < deadline {
        match listener.poll_notification().unwrap() {
            Some(n) => later.push(n),
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    listener.query_simple("SELECT 1").unwrap();
    later.extend(listener.drain_notifications());
    assert!(later.iter().any(|n| n.channel == "with space"));
    assert!(
        !later.iter().any(|n| n.channel == "MixedCase"),
        "{:?}",
        later
    );
}

#[test]
fn test_regression_commit_of_failed_transaction_is_an_error() {
    use chopin_pg::protocol::TransactionStatus;
    let Some(mut db) = TestDb::with_schema(ITEMS_DDL) else {
        return;
    };
    let count = |conn: &mut PgConnection| -> i64 {
        conn.query("SELECT count(*) FROM items", &[]).unwrap()[0]
            .get_typed(0)
            .unwrap()
    };

    // The closure swallows an error, then returns Ok: COMMIT rolls back.
    let res: PgResult<()> = db.conn.transaction(|tx| {
        tx.execute("INSERT INTO items (name) VALUES ('lost')", &[])?;
        let swallowed = tx.execute("SELECT 1/0", &[]);
        assert!(swallowed.is_err());
        Ok(())
    });
    let err = res.expect_err("transaction() must not report success for a rolled-back COMMIT");
    assert_eq!(err.sql_state(), Some("25P02"), "{}", err);
    assert_eq!(db.conn.transaction_status(), TransactionStatus::Idle);
    assert_eq!(count(&mut db.conn), 0);

    // Same through begin()/commit().
    db.conn.begin().unwrap();
    db.conn
        .execute("INSERT INTO items (name) VALUES ('lost too')", &[])
        .unwrap();
    assert!(db.conn.query("SELECT 1/0", &[]).is_err());
    let err = db.conn.commit().unwrap_err();
    assert_eq!(err.sql_state(), Some("25P02"));
    assert!(!err.is_transient());
    assert_eq!(db.conn.transaction_status(), TransactionStatus::Idle);
    assert_eq!(count(&mut db.conn), 0);

    // A healthy transaction still commits, and the connection is reusable.
    db.conn
        .transaction(|tx| {
            tx.execute("INSERT INTO items (name) VALUES ('kept')", &[])?;
            Ok(())
        })
        .unwrap();
    assert_eq!(count(&mut db.conn), 1);
}

/// After `ALTER TABLE … ADD COLUMN`, a cached `SELECT *` fails at Bind with
/// 0A000; it must be evicted and re-prepared instead of failing forever.
#[test]
fn test_regression_cached_statement_survives_result_type_change() {
    use chopin_pg::protocol::TransactionStatus;
    let Some(mut db) = TestDb::with_schema("CREATE TABLE sc (a INT); INSERT INTO sc VALUES (1);")
    else {
        return;
    };
    let sql = "SELECT * FROM sc";
    assert_eq!(db.conn.query(sql, &[]).unwrap()[0].len(), 1);

    // Outside a transaction: transparently re-prepared.
    db.conn
        .execute_batch("ALTER TABLE sc ADD COLUMN b TEXT DEFAULT 'x'")
        .unwrap();
    for _ in 0..3 {
        let rows = db.conn.query(sql, &[]).unwrap();
        assert_eq!(rows[0].len(), 2);
        assert_eq!(rows[0].get_typed::<String>(1).unwrap(), "x");
    }

    // Inside a transaction: the failed Bind aborts it, so the error is
    // returned — but only once; after rollback the statement works again.
    db.conn
        .execute_batch("ALTER TABLE sc ADD COLUMN c INT DEFAULT 7")
        .unwrap();
    db.conn.begin().unwrap();
    let err = db.conn.query(sql, &[]).unwrap_err();
    assert_eq!(err.sql_state(), Some("0A000"), "{}", err);
    assert_eq!(db.conn.transaction_status(), TransactionStatus::Failed);
    db.conn.rollback().unwrap();
    let rows = db.conn.query(sql, &[]).unwrap();
    assert_eq!(rows[0].len(), 3);
    assert_eq!(rows[0].get_typed::<i32>(2).unwrap(), 7);
    // ... and inside the next transaction as well.
    db.conn
        .transaction(|tx| {
            assert_eq!(tx.query(sql, &[])?[0].len(), 3);
            Ok(())
        })
        .unwrap();

    // Streaming cursor path.
    db.conn
        .execute_batch("ALTER TABLE sc ADD COLUMN d INT DEFAULT 8")
        .unwrap();
    {
        let mut cursor = db.conn.query_cursor(sql, &[], 10).unwrap();
        let rows = cursor.fetch().unwrap();
        assert_eq!(rows[0].len(), 4);
        assert_eq!(rows[0].get_typed::<i32>(3).unwrap(), 8);
    }

    // Pipeline path: stale first query → retried.
    db.conn
        .execute_batch("ALTER TABLE sc ADD COLUMN e INT DEFAULT 9")
        .unwrap();
    let results = db
        .conn
        .pipeline(&[(sql, &[]), ("SELECT 2::int4", &[])])
        .unwrap();
    assert_eq!(results[0][0].len(), 5);

    // Stale query later in a pipeline: earlier queries already ran, so the
    // error is returned once; the next call succeeds.
    db.conn
        .execute_batch("ALTER TABLE sc ADD COLUMN f INT DEFAULT 10")
        .unwrap();
    let err = db
        .conn
        .pipeline(&[("SELECT 2::int4", &[]), (sql, &[])])
        .unwrap_err();
    assert_eq!(err.sql_state(), Some("0A000"));
    let results = db
        .conn
        .pipeline(&[("SELECT 2::int4", &[]), (sql, &[])])
        .unwrap();
    assert_eq!(results[1][0].len(), 6);
    assert!(!db.conn.is_broken());
}

/// Prepared statements removed behind the cache's back (`DEALLOCATE`) must
/// not make the cached SQL fail forever with 26000.
#[test]
fn test_regression_cached_statement_survives_deallocate() {
    use chopin_pg::protocol::TransactionStatus;
    let Some(mut db) = TestDb::open() else { return };
    let q = "SELECT $1::int4 + 1";
    let run = |conn: &mut PgConnection| -> PgResult<i32> {
        conn.query_one(q, &[&41i32])?.get_typed::<i32>(0)
    };
    assert_eq!(run(&mut db.conn).unwrap(), 42);

    // DEALLOCATE ALL (any protocol): the driver drops its whole cache.
    db.conn.execute_batch("DEALLOCATE ALL").unwrap();
    assert_eq!(db.conn.cached_statements(), 0);
    assert_eq!(run(&mut db.conn).unwrap(), 42);
    db.conn.query("DEALLOCATE ALL", &[]).unwrap();
    assert_eq!(run(&mut db.conn).unwrap(), 42);

    // DEALLOCATE of the specific statement: Bind fails with 26000, the
    // entry is evicted and the query re-prepared.
    let deallocate_q = |conn: &mut PgConnection| {
        let rows = conn
            .query(
                "SELECT name FROM pg_prepared_statements WHERE statement = $1",
                &[&q],
            )
            .unwrap();
        let name: String = rows[0].get_typed(0).unwrap();
        conn.execute_batch(&format!(
            "DEALLOCATE {}",
            chopin_pg::quote_ident(&name).unwrap()
        ))
        .unwrap();
    };
    deallocate_q(&mut db.conn);
    for _ in 0..3 {
        assert_eq!(run(&mut db.conn).unwrap(), 42);
    }

    // Inside a transaction: error once (the transaction is aborted), then OK.
    deallocate_q(&mut db.conn);
    db.conn.begin().unwrap();
    let err = run(&mut db.conn).unwrap_err();
    assert_eq!(err.sql_state(), Some("26000"), "{}", err);
    assert_eq!(db.conn.transaction_status(), TransactionStatus::Failed);
    db.conn.rollback().unwrap();
    assert_eq!(run(&mut db.conn).unwrap(), 42);
    assert!(!db.conn.is_broken());
}

/// A wrong password is SQLSTATE 28P01, which must be classified permanent
/// so `retry()` does not hammer the server.
#[test]
fn test_regression_wrong_password_is_permanent_and_not_retried() {
    if PgConnection::connect(&admin_cfg()).is_err() {
        return; // no server
    }
    let mut cfg = admin_cfg();
    cfg.password = chopin_pg::SecretString::new("definitely-not-the-password");
    let mut attempts = 0;
    let res = chopin_pg::error::retry(3, || {
        attempts += 1;
        PgConnection::connect(&cfg)
    });
    let err = match res {
        Ok(_) => return, // the server does not check passwords (trust auth)
        Err(e) => e,
    };
    assert_eq!(err.sql_state(), Some("28P01"), "{:?}", err);
    assert_eq!(err.classify(), chopin_pg::ErrorClass::Permanent);
    assert!(!err.is_transient());
    assert_eq!(attempts, 1, "a permanent error must not be retried");
}

/// A scripted fake PostgreSQL server that runs a SCRAM-SHA-256 exchange
/// for the password [`fake_scram::PASSWORD`], deviating from the protocol
/// as instructed.
mod fake_scram {
    use chopin_pg::auth::{base64_decode, base64_encode, hmac_sha256, sha256};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread::JoinHandle;
    use std::time::Duration;

    pub const PASSWORD: &str = "pencil";
    const SALT: &[u8] = b"chopin-fake-salt";

    /// What the server sends after the client-final-message.
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub enum Final {
        /// SASLFinal with the correct ServerSignature.
        Valid,
        /// No SASLFinal at all — straight to AuthenticationOk.
        Missing,
        /// SASLFinal with a ServerSignature that is off by one bit.
        WrongSignature,
        /// SASLFinal carrying `e=` (server-error).
        ServerError,
    }

    /// What the server observed from the client.
    #[derive(Debug, Default)]
    pub struct Seen {
        pub mechanism: Option<String>,
        pub client_first: Option<String>,
        pub client_final: Option<String>,
        pub proof_valid: Option<bool>,
    }

    fn msg(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut v = vec![tag];
        v.extend_from_slice(&((body.len() + 4) as u32).to_be_bytes());
        v.extend_from_slice(body);
        v
    }

    fn auth(code: i32, data: &[u8]) -> Vec<u8> {
        let mut body = code.to_be_bytes().to_vec();
        body.extend_from_slice(data);
        msg(b'R', &body)
    }

    /// Read one message (`tagged`: with a type byte). `None` on EOF/error.
    fn read_msg(s: &mut TcpStream, tagged: bool) -> Option<(u8, Vec<u8>)> {
        let mut tag = [0u8; 1];
        if tagged {
            s.read_exact(&mut tag).ok()?;
        }
        let mut len = [0u8; 4];
        s.read_exact(&mut len).ok()?;
        let len = (u32::from_be_bytes(len) as usize).checked_sub(4)?;
        let mut body = vec![0u8; len];
        s.read_exact(&mut body).ok()?;
        Some((tag[0], body))
    }

    fn pbkdf2(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
        let mut salt_1 = salt.to_vec();
        salt_1.extend_from_slice(&1u32.to_be_bytes());
        let mut u = hmac_sha256(password, &salt_1);
        let mut out = u;
        for _ in 1..iterations {
            u = hmac_sha256(password, &u);
            for (o, x) in out.iter_mut().zip(u) {
                *o ^= x;
            }
        }
        out
    }

    /// Start a one-connection fake server offering `mechanisms` and
    /// announcing `iterations` (sent verbatim as `i=`).  Join the handle
    /// after the client has gone away to get what the server saw.
    pub fn spawn(
        mechanisms: &'static [&'static str],
        iterations: &'static str,
        fin: Final,
    ) -> (u16, JoinHandle<Seen>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let mut seen = Seen::default();
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();

            // With the `tls` feature the client first sends an SSLRequest
            // (sslmode=prefer): refuse it, then read the StartupMessage.
            let Some((_, first)) = read_msg(&mut s, false) else {
                return seen;
            };
            if first == 80877103i32.to_be_bytes() {
                s.write_all(b"N").unwrap();
                if read_msg(&mut s, false).is_none() {
                    return seen;
                }
            }

            let mut list = Vec::new();
            for m in mechanisms {
                list.extend_from_slice(m.as_bytes());
                list.push(0);
            }
            list.push(0);
            s.write_all(&auth(10, &list)).unwrap();

            // SASLInitialResponse: mechanism\0, Int32 length, client-first.
            let Some((b'p', body)) = read_msg(&mut s, true) else {
                return seen;
            };
            let nul = body.iter().position(|&b| b == 0).unwrap();
            seen.mechanism = Some(String::from_utf8(body[..nul].to_vec()).unwrap());
            let client_first = String::from_utf8(body[nul + 5..].to_vec()).unwrap();
            seen.client_first = Some(client_first.clone());
            let bare = client_first[client_first.find(",,").unwrap() + 2..].to_string();
            let client_nonce = bare
                .split(',')
                .find_map(|a| a.strip_prefix("r="))
                .unwrap()
                .to_string();

            let server_first = format!(
                "r={}FakeServerNonce,s={},i={}",
                client_nonce,
                base64_encode(SALT),
                iterations
            );
            s.write_all(&auth(11, server_first.as_bytes())).unwrap();

            let Some((b'p', client_final)) = read_msg(&mut s, true) else {
                return seen;
            };
            let client_final = String::from_utf8(client_final).unwrap();
            seen.client_final = Some(client_final.clone());

            let (without_proof, proof_b64) = client_final.rsplit_once(",p=").unwrap();
            let auth_message = format!("{},{},{}", bare, server_first, without_proof);
            let salted = pbkdf2(PASSWORD.as_bytes(), SALT, iterations.parse().unwrap());
            let client_key = hmac_sha256(&salted, b"Client Key");
            let stored_key = sha256(&client_key);
            let client_signature = hmac_sha256(&stored_key, auth_message.as_bytes());
            let proof = base64_decode(proof_b64).unwrap();
            let recovered: Vec<u8> = proof
                .iter()
                .zip(client_signature.iter())
                .map(|(p, s)| p ^ s)
                .collect();
            seen.proof_valid = Some(sha256(&recovered) == stored_key);

            let server_key = hmac_sha256(&salted, b"Server Key");
            let mut server_signature = hmac_sha256(&server_key, auth_message.as_bytes());
            match fin {
                Final::Valid => {}
                Final::WrongSignature => server_signature[0] ^= 1,
                Final::Missing | Final::ServerError => {}
            }
            let final_msg = match fin {
                Final::Missing => None,
                Final::ServerError => Some(b"e=invalid-proof".to_vec()),
                Final::Valid | Final::WrongSignature => {
                    Some(format!("v={}", base64_encode(&server_signature)).into_bytes())
                }
            };
            if let Some(data) = final_msg {
                let _ = s.write_all(&auth(12, &data));
            }
            // AuthenticationOk + BackendKeyData + ReadyForQuery: a correct
            // client only accepts these after verifying the signature.
            let _ = s.write_all(&auth(0, &[]));
            let _ = s.write_all(&msg(b'K', &[0, 0, 0, 1, 0, 0, 0, 2]));
            let _ = s.write_all(&msg(b'Z', b"I"));
            // Wait for the client to hang up.
            let mut sink = [0u8; 256];
            while matches!(s.read(&mut sink), Ok(n) if n > 0) {}
            seen
        });
        (port, handle)
    }
}

/// Connect to a fresh fake SCRAM server; returns the client result and
/// what the server saw.
fn fake_scram_connect(
    mechanisms: &'static [&'static str],
    iterations: &'static str,
    fin: fake_scram::Final,
) -> (PgResult<()>, fake_scram::Seen) {
    let (port, server) = fake_scram::spawn(mechanisms, iterations, fin);
    let cfg = PgConfig::new("127.0.0.1", port, "fake", fake_scram::PASSWORD, "db");
    let res = PgConnection::connect(&cfg).map(drop);
    (res, server.join().unwrap())
}

#[test]
fn test_regression_scram_valid_exchange_with_fake_server() {
    use fake_scram::Final;
    // PLUS is offered, but without TLS the client must pick plain
    // SCRAM-SHA-256 with the `n` channel-binding flag.
    let (res, seen) = fake_scram_connect(
        &["SCRAM-SHA-256-PLUS", "SCRAM-SHA-256"],
        "4096",
        Final::Valid,
    );
    res.unwrap();
    assert_eq!(seen.mechanism.as_deref(), Some("SCRAM-SHA-256"));
    assert!(seen.client_first.unwrap().starts_with("n,,"));
    assert_eq!(seen.proof_valid, Some(true));

    // Mechanism list without -PLUS.
    let (res, seen) = fake_scram_connect(&["SCRAM-SHA-256"], "1", Final::Valid);
    res.unwrap();
    assert_eq!(seen.mechanism.as_deref(), Some("SCRAM-SHA-256"));
    assert_eq!(seen.proof_valid, Some(true));
}

#[test]
fn test_regression_scram_requires_server_signature() {
    use fake_scram::Final;
    // The server never sends the server-final-message (v=) and goes
    // straight to AuthenticationOk: no mutual authentication.
    let (res, seen) = fake_scram_connect(&["SCRAM-SHA-256"], "4096", Final::Missing);
    assert_eq!(seen.proof_valid, Some(true));
    match res {
        Err(PgError::Auth(msg)) => assert!(msg.contains("AuthenticationOk"), "{}", msg),
        other => panic!("missing server-final must be rejected, got {:?}", other),
    }

    // Wrong server signature.
    let (res, _) = fake_scram_connect(&["SCRAM-SHA-256"], "4096", Final::WrongSignature);
    match res {
        Err(PgError::Auth(msg)) => assert!(msg.contains("signature"), "{}", msg),
        other => panic!("wrong server signature must be rejected, got {:?}", other),
    }

    // server-error attribute.
    let (res, _) = fake_scram_connect(&["SCRAM-SHA-256"], "4096", Final::ServerError);
    match res {
        Err(PgError::Auth(msg)) => assert!(msg.contains("invalid-proof"), "{}", msg),
        other => panic!("e= must be rejected, got {:?}", other),
    }
}

#[test]
fn test_regression_scram_rejects_bad_iteration_counts() {
    use fake_scram::Final;
    for iterations in ["0", "4294967295", "1000001", "-5", "abc"] {
        let start = std::time::Instant::now();
        let (res, seen) = fake_scram_connect(&["SCRAM-SHA-256"], iterations, Final::Valid);
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "i={} must be rejected without running the KDF",
            iterations
        );
        match res {
            Err(PgError::Auth(msg)) => assert!(msg.contains("iteration"), "{}", msg),
            other => panic!("i={} must be rejected, got {:?}", iterations, other),
        }
        assert!(
            seen.client_final.is_none(),
            "no proof may be sent for i={}",
            iterations
        );
    }
}

#[test]
fn test_regression_scram_mechanism_negotiation_errors() {
    use fake_scram::Final;
    // Only -PLUS offered but the connection is not TLS.
    let (res, seen) = fake_scram_connect(&["SCRAM-SHA-256-PLUS"], "4096", Final::Valid);
    match res {
        Err(PgError::Auth(msg)) => assert!(msg.contains("TLS"), "{}", msg),
        other => panic!("expected a clear error, got {:?}", other),
    }
    assert!(seen.mechanism.is_none());

    // Nothing supported.
    let (res, seen) = fake_scram_connect(&["OAUTHBEARER", "SCRAM-SHA-1"], "4096", Final::Valid);
    match res {
        Err(PgError::Auth(msg)) => {
            assert!(msg.contains("OAUTHBEARER, SCRAM-SHA-1"), "{}", msg)
        }
        other => panic!("expected a clear error, got {:?}", other),
    }
    assert!(seen.mechanism.is_none());
}

// ─── TLS integration tests (feature = "tls") ─────────────────────────────────
//
// These tests verify TLS connection modes against the local PostgreSQL instance.
// All tests skip gracefully when the server is not reachable or not TLS-capable.

#[cfg(feature = "tls")]
mod tls {
    use super::pg_config;
    use chopin_pg::{PgConfig, PgConnection, SslMode};

    /// Build a connection config to the local test server with the given SSL mode.
    fn tls_cfg(mode: SslMode) -> PgConfig {
        pg_config("postgres").with_ssl_mode(mode)
    }

    // ─── sslmode=disable ──────────────────────────────────────────────────────

    /// Plain-text connection with TLS explicitly disabled still works.
    #[test]
    fn test_tls_disable_connects_and_queries() {
        let cfg = tls_cfg(SslMode::Disable);
        let mut conn = match PgConnection::connect(&cfg) {
            Ok(c) => c,
            Err(_) => return, // server not available → skip
        };
        let rows = conn.query("SELECT 1 AS n", &[]).unwrap();
        let n: i32 = rows[0].get_typed(0).unwrap();
        assert_eq!(n, 1);
    }

    // ─── sslmode=prefer ───────────────────────────────────────────────────────

    /// Prefer-mode upgrades to TLS when available, silently falls back to
    /// plaintext when the server does not support TLS.
    #[test]
    fn test_tls_prefer_connects_and_queries() {
        let cfg = tls_cfg(SslMode::Prefer);
        let mut conn = match PgConnection::connect(&cfg) {
            Ok(c) => c,
            Err(_) => return, // server not available → skip
        };
        let rows = conn.query("SELECT 2 AS n", &[]).unwrap();
        let n: i32 = rows[0].get_typed(0).unwrap();
        assert_eq!(n, 2);
    }

    // ─── sslmode=require ──────────────────────────────────────────────────────

    /// Require-mode either connects via TLS or returns a clear error that the
    /// server does not support SSL.  A connection-refused error is also fine
    /// (server not running).
    #[test]
    fn test_tls_require_either_connects_or_returns_clear_error() {
        let cfg = tls_cfg(SslMode::Require);
        match PgConnection::connect(&cfg) {
            Ok(mut conn) => {
                // TLS is available on this server — verify a query works.
                let rows = conn.query("SELECT 3 AS n", &[]).unwrap();
                let n: i32 = rows[0].get_typed(0).unwrap();
                assert_eq!(n, 3);
            }
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("does not support SSL")
                        || msg.contains("Connection refused")
                        || msg.contains("os error"),
                    "unexpected error for sslmode=require: {msg}"
                );
            }
        }
    }

    // ─── sslmode=verify-full ──────────────────────────────────────────────────

    /// verify-full is the strictest mode: TLS + cert verification + hostname
    /// match. On a local dev server without TLS the expected failure message
    /// must say "does not support SSL".
    #[test]
    fn test_tls_verify_full_either_connects_or_returns_clear_error() {
        let cfg = tls_cfg(SslMode::VerifyFull);
        match PgConnection::connect(&cfg) {
            Ok(mut conn) => {
                let rows = conn.query("SELECT 4 AS n", &[]).unwrap();
                let n: i32 = rows[0].get_typed(0).unwrap();
                assert_eq!(n, 4);
            }
            Err(e) => {
                let msg = e.to_string();
                assert!(
                    msg.contains("does not support SSL")
                        || msg.contains("TLS")
                        || msg.contains("Connection refused")
                        || msg.contains("os error"),
                    "unexpected error for sslmode=verify-full: {msg}"
                );
            }
        }
    }

    // ─── custom CA bundle ─────────────────────────────────────────────────────

    /// When a non-existent CA bundle path is configured the driver must return
    /// a descriptive error that names the file — not panic or produce a cryptic
    /// message.  The test is meaningful only when the server supports TLS; if
    /// the server rejects TLS or is unreachable other error messages are also
    /// accepted.
    #[test]
    fn test_tls_require_nonexistent_ca_bundle_returns_descriptive_error() {
        let cfg = pg_config("postgres")
            .with_ssl_mode(SslMode::Require)
            .with_ssl_root_cert("/nonexistent/aws-rds-global-bundle.pem");
        match PgConnection::connect(&cfg) {
            Ok(_) => {} // unlikely but valid if server ignores cert
            Err(e) => {
                let msg = e.to_string();
                // One of three things can happen depending on server TLS support:
                //  a) server reachable + TLS available → driver tries to load cert → "Cannot open sslrootcert"
                //  b) server reachable + no TLS       → "does not support SSL"
                //  c) server not reachable             → "Connection refused" / "os error"
                assert!(
                    msg.contains("Cannot open sslrootcert")
                        || msg.contains("does not support SSL")
                        || msg.contains("Connection refused")
                        || msg.contains("os error"),
                    "unexpected error when CA bundle is missing: {msg}"
                );
            }
        }
    }

    // ─── URL parsing ──────────────────────────────────────────────────────────

    /// `sslmode=verify-full` is round-tripped through the URL parser correctly.
    #[test]
    fn test_from_url_sslmode_verify_full_parsed() {
        let cfg = PgConfig::from_url(
            "postgres://chopin:chopin@localhost:5432/postgres?sslmode=verify-full",
        )
        .unwrap();
        assert_eq!(cfg.ssl_mode, SslMode::VerifyFull);
        assert!(cfg.ssl_root_cert.is_none());
    }

    /// Both `sslmode` and `sslrootcert` are parsed from the URL query string.
    #[test]
    fn test_from_url_sslmode_and_sslrootcert_parsed() {
        let cfg = PgConfig::from_url(
            "postgres://u:p@host:5432/db?sslmode=require&sslrootcert=/tmp/bundle.pem",
        )
        .unwrap();
        assert_eq!(cfg.ssl_mode, SslMode::Require);
        assert_eq!(cfg.ssl_root_cert.as_deref(), Some("/tmp/bundle.pem"));
    }

    /// `sslmode=verify-ca` maps to `SslMode::Require` (cert check, no hostname check).
    #[test]
    fn test_from_url_sslmode_verify_ca_maps_to_require() {
        let cfg = PgConfig::from_url("postgres://u:p@host:5432/db?sslmode=verify-ca").unwrap();
        assert_eq!(cfg.ssl_mode, SslMode::Require);
    }

    /// Default SSL mode is `Prefer` when no `sslmode` query param is given.
    #[test]
    fn test_from_url_default_sslmode_is_prefer() {
        let cfg = PgConfig::from_url("postgres://u:p@localhost:5432/db").unwrap();
        assert_eq!(cfg.ssl_mode, SslMode::Prefer);
    }
}
