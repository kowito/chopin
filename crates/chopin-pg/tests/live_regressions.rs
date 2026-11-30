//! Live regression tests for value decoding, parameter typing and
//! connection handling.
//!
//! Uses the same `PG_HOST` / `PG_PORT` / `PG_USER` / `PG_PASSWORD`
//! environment variables as `integration_test.rs` (defaults `localhost`,
//! `5432`, `chopin`, `chopin`) and connects to the `postgres` database.
//! Every test is silently skipped when the server is unreachable.

use chopin_pg::types::oid;
use chopin_pg::{PgConfig, PgConnection, PgError, PgValue, ToSql, quote_ident};
use std::time::{Duration, Instant};

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn host() -> String {
    env_or("PG_HOST", "localhost")
}

fn port() -> u16 {
    env_or("PG_PORT", "5432").parse().expect("PG_PORT")
}

fn pg_config(database: &str) -> PgConfig {
    PgConfig::new(
        &host(),
        port(),
        &env_or("PG_USER", "chopin"),
        &env_or("PG_PASSWORD", "chopin"),
        database,
    )
}

fn connect() -> Option<PgConnection> {
    PgConnection::connect(&pg_config("postgres")).ok()
}

/// The single value of a one-row, one-column result.
fn one(rows: &[chopin_pg::Row]) -> PgValue {
    assert_eq!(rows.len(), 1);
    rows[0].get(0).unwrap()
}

// ─── Result formats: types without a binary decoder ──────────────────────────

/// Types the driver cannot decode in binary are requested in text format,
/// so they arrive as the server's own text rendering (they used to be
/// lossy-UTF-8 garbage decoded from their binary form).
#[test]
fn test_types_without_binary_decoder_return_server_text() {
    let Some(mut conn) = connect() else { return };
    let cases: &[(&str, bool)] = &[
        ("'[1,10)'::int4range", true),
        ("'[1,10)'::int8range", true),
        ("'[1.5,2.5]'::numrange", true),
        ("'[2024-01-01 10:00,2024-01-02)'::tsrange", true),
        (
            "'[2024-01-01 10:00+07,2024-01-02 00:00+00)'::tstzrange",
            true,
        ),
        ("'[2024-01-01,2024-02-01)'::daterange", true),
        ("'empty'::int4range", true),
        ("ARRAY['2024-01-01'::date, NULL]", false),
        ("ARRAY['2024-01-01 10:00+07'::timestamptz]", false),
        ("ARRAY['\\x00ff5c'::bytea]", false),
        ("ARRAY[3000000000::oid, 1::oid]", false),
        ("ARRAY['-1 day 01:30'::interval]", false),
        ("'12:00+07'::timetz", false),
        ("12.34::money", false),
        ("'(1,2),(3,4)'::box", false),
        ("'<(0,0),1>'::circle", false),
        ("'{1,2,3}'::line", false),
        ("'[(0,0),(1,1)]'::lseg", false),
        ("'((0,0),(1,1),(2,0))'::path", false),
        ("'((0,0),(1,1),(2,0))'::polygon", false),
        ("ROW(1, 'a b', NULL)", false),
        ("'x'::\"char\"", false),
    ];
    for &(expr, is_range) in cases {
        let sql = format!("SELECT {e}, ({e})::text", e = expr);
        let extended = conn.query(&sql, &[]).unwrap();
        let simple = conn.query_simple(&sql).unwrap();
        for rows in [extended, simple] {
            let text: String = rows[0].get_typed(1).unwrap();
            let want = if is_range {
                PgValue::Range(text.clone())
            } else {
                PgValue::Text(text.clone())
            };
            assert_eq!(rows[0].get(0).unwrap(), want, "{}", expr);
            assert_eq!(rows[0].get_str(0).unwrap(), Some(text.as_str()), "{}", expr);
        }
    }
}

#[test]
fn test_mixed_result_formats_in_one_row() {
    let Some(mut conn) = connect() else { return };
    let sql = "SELECT 7::int4, '[1,2)'::int4range, 'x'::text, 12.5::money, \
               '2024-01-01 00:00:00+00'::timestamptz, ARRAY[1,2]::int4[], NULL::box";
    // Twice: once preparing the statement, once from the cache.
    for _ in 0..2 {
        let rows = conn.query(sql, &[]).unwrap();
        let r = &rows[0];
        assert_eq!(r.get(0).unwrap(), PgValue::Int4(7));
        assert_eq!(r.get(1).unwrap(), PgValue::Range("[1,2)".into()));
        assert_eq!(r.get(2).unwrap(), PgValue::Text("x".into()));
        assert!(matches!(r.get(3).unwrap(), PgValue::Text(s) if s.contains("12.50")));
        assert_eq!(r.get(4).unwrap(), PgValue::Timestamptz(757_382_400_000_000));
        assert_eq!(
            r.get(5).unwrap(),
            PgValue::Array(vec![PgValue::Int4(1), PgValue::Int4(2)])
        );
        assert_eq!(r.get(6).unwrap(), PgValue::Null);
    }
    // Pipelines and cursors use the same per-column formats.
    let p: &[(&str, &[&dyn ToSql])] = &[(sql, &[]), ("SELECT '[3,4)'::int8range", &[])];
    let res = conn.pipeline(p).unwrap();
    assert_eq!(res[0][0].get(1).unwrap(), PgValue::Range("[1,2)".into()));
    assert_eq!(res[1][0].get(0).unwrap(), PgValue::Range("[3,4)".into()));
    let mut cur = conn
        .query_cursor(
            "SELECT '[5,6)'::int4range FROM generate_series(1, 3)",
            &[],
            2,
        )
        .unwrap();
    let batch = cur.fetch().unwrap();
    assert_eq!(batch[0].get(0).unwrap(), PgValue::Range("[5,6)".into()));
}

#[test]
fn test_multi_dimensional_and_binary_arrays() {
    let Some(mut conn) = connect() else { return };
    let row = |a: i32, b: i32| PgValue::Array(vec![PgValue::Int4(a), PgValue::Int4(b)]);
    let sql = "SELECT '{{1,2},{3,4}}'::int4[]";
    assert_eq!(
        one(&conn.query(sql, &[]).unwrap()),
        PgValue::Array(vec![row(1, 2), row(3, 4)])
    );
    // Text format (simple query) is the server rendering.
    assert_eq!(
        one(&conn.query_simple(sql).unwrap()),
        PgValue::Text("{{1,2},{3,4}}".into())
    );
}

// ─── Text-format parsing (simple query protocol) ─────────────────────────────

/// The value decoded from the text rendering (simple query) must equal the
/// value decoded from the binary format (extended query).
fn assert_text_matches_binary(conn: &mut PgConnection, sql: &str) {
    let text = one(&conn.query_simple(sql).unwrap());
    let binary = one(&conn.query(sql, &[]).unwrap());
    assert_eq!(text, binary, "{}", sql);
}

#[test]
fn test_timestamptz_text_respects_utc_offset() {
    let Some(mut conn) = connect() else { return };
    let literals = [
        "2024-03-15 10:00:00.123456+07",
        "2024-03-15 03:00:00+00",
        "2024-03-15 10:00:00.5-03:30",
        "2024-07-01 12:00:00.000001+00",
        "1900-01-01 00:00:00+00",
        "0044-03-15 10:00:00+00 BC",
        "infinity",
        "-infinity",
    ];
    for tz in ["Asia/Bangkok", "America/St_Johns", "UTC", "Asia/Kathmandu"] {
        conn.query_simple(&format!("SET TimeZone = '{}'", tz))
            .unwrap();
        for lit in literals {
            assert_text_matches_binary(&mut conn, &format!("SELECT '{}'::timestamptz", lit));
        }
    }
    // Under Asia/Bangkok 1900 renders with the LMT offset +06:42:04.
    conn.query_simple("SET TimeZone = 'Asia/Bangkok'").unwrap();
    let rows = conn
        .query_simple("SELECT '1900-01-01 00:00:00+00'::timestamptz::text")
        .unwrap();
    assert!(rows[0].get_str(0).unwrap().unwrap().ends_with("+06:42:04"));
}

#[test]
fn test_dates_and_timestamps_text_matches_binary() {
    let Some(mut conn) = connect() else { return };
    for lit in [
        "'infinity'::date",
        "'-infinity'::date",
        "'0044-03-15 BC'::date",
        "'4713-01-01 BC'::date",
        "'2024-02-29'::date",
        "'294276-12-31'::date",
        "'infinity'::timestamp",
        "'-infinity'::timestamp",
        "'2024-03-15 10:00:00.25'::timestamp",
        "'0001-01-01 00:00:00 BC'::timestamp",
        "'24:00:00'::time",
        "'13:14:15.000001'::time",
    ] {
        assert_text_matches_binary(&mut conn, &format!("SELECT {}", lit));
    }
}

#[test]
fn test_interval_text_matches_binary_in_every_style() {
    let Some(mut conn) = connect() else { return };
    let intervals = [
        "-01:30:00",
        "-1 day -01:30:00",
        "1 year 2 mons -3 days +04:05:06.5",
        "-1 year -2 months",
        "-3 days -04:05:06",
        "1 year -2 days 3 hours",
        "0",
        "1.5 seconds",
        "-0.000001 seconds",
        "100 hours",
        "-1 day 2 hours",
        "2 weeks",
        "-178000000 years",
    ];
    for style in ["postgres", "postgres_verbose", "sql_standard", "iso_8601"] {
        conn.query_simple(&format!("SET IntervalStyle = '{}'", style))
            .unwrap();
        for iv in intervals {
            // The literal itself is read according to IntervalStyle, and a
            // prepared statement keeps the value it was prepared with: use
            // a distinct statement per style.
            let sql = format!("SELECT '{}'::interval /* {} */", iv, style);
            assert_text_matches_binary(&mut conn, &sql);
        }
    }
}

#[test]
fn test_bytea_text_in_hex_and_escape_output() {
    let Some(mut conn) = connect() else { return };
    for output in ["hex", "escape"] {
        conn.query_simple(&format!("SET bytea_output = '{}'", output))
            .unwrap();
        for lit in ["'\\x00ff5c41'::bytea", "''::bytea", "'\\x5c5c'::bytea"] {
            assert_text_matches_binary(&mut conn, &format!("SELECT {}", lit));
        }
    }
    assert_eq!(
        one(&conn.query_simple("SELECT '\\x00ff5c41'::bytea").unwrap()),
        PgValue::Bytes(vec![0, 0xff, 0x5c, 0x41])
    );
}

#[test]
fn test_oid_above_2_pow_31() {
    let Some(mut conn) = connect() else { return };
    let sql = "SELECT 3000000000::oid";
    assert_eq!(
        one(&conn.query(sql, &[]).unwrap()),
        PgValue::Oid(3_000_000_000)
    );
    assert_eq!(
        one(&conn.query_simple(sql).unwrap()),
        PgValue::Oid(3_000_000_000)
    );
    let rows = conn.query("SELECT $1::oid", &[&3_000_000_123u32]).unwrap();
    assert_eq!(rows[0].get_typed::<u32>(0).unwrap(), 3_000_000_123);
    // A small OID still reads as i32.
    let rows = conn.query("SELECT 'pg_class'::regclass::oid", &[]).unwrap();
    assert_eq!(rows[0].get_typed::<i32>(0).unwrap(), 1259);
}

#[test]
fn test_get_str_only_returns_text_representations() {
    let Some(mut conn) = connect() else { return };
    let sql = "SELECT 42::int4, 'hi'::text, '{\"a\": 1}'::jsonb, '{\"b\":2}'::json";
    let rows = conn.query(sql, &[]).unwrap();
    // The binary int4 used to come back as "\0\0\0*".
    assert!(rows[0].get_str(0).is_err());
    assert_eq!(rows[0].get_typed::<String>(0).unwrap(), "42");
    assert_eq!(rows[0].get_str(1).unwrap(), Some("hi"));
    assert_eq!(rows[0].get_str(2).unwrap(), Some("{\"a\": 1}"));
    assert_eq!(rows[0].get_str(3).unwrap(), Some("{\"b\":2}"));
    let rows = conn.query_simple(sql).unwrap();
    assert_eq!(rows[0].get_str(0).unwrap(), Some("42"));
}

// ─── Parameter types ─────────────────────────────────────────────────────────

#[test]
fn test_binary_params_are_declared_with_their_type() {
    let Some(mut conn) = connect() else { return };
    // i64 bound to int4 used to fail with 22P03, i32 to int8 with 08P01.
    assert_eq!(
        one(&conn.query("SELECT $1::int4", &[&5i64]).unwrap()),
        PgValue::Int4(5)
    );
    assert_eq!(
        one(&conn.query("SELECT $1::int8", &[&5i32]).unwrap()),
        PgValue::Int8(5)
    );
    assert_eq!(
        one(&conn.query("SELECT $1::float8", &[&1.5f32]).unwrap()),
        PgValue::Float8(1.5)
    );
    assert_eq!(
        one(&conn.query("SELECT $1::int2", &[&7i64]).unwrap()),
        PgValue::Int2(7)
    );
    // Without context the parameter keeps its own type (was "\0\0\0*").
    assert_eq!(
        one(&conn.query("SELECT $1", &[&42i32]).unwrap()),
        PgValue::Int4(42)
    );
    // An out-of-range conversion is a clean server error.
    let err = conn
        .query("SELECT $1::int4", &[&5_000_000_000i64])
        .unwrap_err();
    assert_eq!(err.sql_state(), Some("22003"), "{:?}", err);
    assert!(!conn.is_broken());

    conn.execute_batch(
        "CREATE TEMP TABLE param_types (id bigint, n numeric, j json, u uuid, d date)",
    )
    .unwrap();
    let n = conn
        .execute(
            "INSERT INTO param_types VALUES ($1, $2, $3, $4, $5)",
            &[
                &7i32,
                &2.5f64,
                &PgValue::Jsonb(b"{\"a\":1}".to_vec()),
                &"550e8400-e29b-41d4-a716-446655440000",
                &"2024-03-15",
            ],
        )
        .unwrap();
    assert_eq!(n, 1);
    // int4 parameter against a bigint column.
    let rows = conn
        .query("SELECT id FROM param_types WHERE id = $1", &[&7i32])
        .unwrap();
    assert_eq!(rows[0].get_typed::<i64>(0).unwrap(), 7);
    let rows = conn
        .query("SELECT n::text FROM param_types WHERE n > $1", &[&2i64])
        .unwrap();
    assert_eq!(rows[0].get_typed::<String>(0).unwrap(), "2.5");
    // jsonb value bound to a json parameter.
    let rows = conn
        .query("SELECT $1::json", &[&PgValue::Jsonb(b"{\"b\":2}".to_vec())])
        .unwrap();
    assert!(rows[0].get_typed::<String>(0).unwrap().contains("\"b\""));
    // Text-format values stay untyped, so strings still bind to uuid/date
    // columns and integer vectors to bigint arrays.
    let rows = conn
        .query(
            "SELECT count(*) FROM param_types WHERE u = $1 AND d = $2",
            &[&"550e8400-e29b-41d4-a716-446655440000", &"2024-03-15"],
        )
        .unwrap();
    assert_eq!(rows[0].get_typed::<i64>(0).unwrap(), 1);
    let rows = conn
        .query(
            "SELECT count(*) FROM param_types WHERE id = ANY($1)",
            &[&vec![7i32, 8]],
        )
        .unwrap();
    assert_eq!(rows[0].get_typed::<i64>(0).unwrap(), 1);
    assert_eq!(
        one(&conn.query("SELECT $1::int8[]", &[&vec![1i32, 2]]).unwrap()),
        PgValue::Array(vec![PgValue::Int8(1), PgValue::Int8(2)])
    );
}

#[test]
fn test_same_sql_with_different_param_types_gets_separate_statements() {
    let Some(mut conn) = connect() else { return };
    let sql = "SELECT $1::int8 + 1";
    let before = conn.cache_stats().size;
    assert_eq!(one(&conn.query(sql, &[&1i32]).unwrap()), PgValue::Int8(2));
    assert_eq!(one(&conn.query(sql, &[&2i64]).unwrap()), PgValue::Int8(3));
    assert_eq!(
        one(&conn.query(sql, &[&None::<i64>]).unwrap()),
        PgValue::Null
    );
    assert_eq!(one(&conn.query(sql, &[&3i32]).unwrap()), PgValue::Int8(4));
    assert_eq!(conn.cache_stats().size, before + 3);

    let p: &[(&str, &[&dyn ToSql])] = &[(sql, &[&10i32]), (sql, &[&20i64]), (sql, &[&30i16])];
    let res = conn.pipeline(p).unwrap();
    let got: Vec<PgValue> = res.iter().map(|r| r[0].get(0).unwrap()).collect();
    assert_eq!(
        got,
        vec![PgValue::Int8(11), PgValue::Int8(21), PgValue::Int8(31)]
    );
}

#[test]
fn test_pipeline_larger_than_statement_cache() {
    let Some(mut conn) = connect() else { return };
    conn.set_statement_cache_capacity(2);
    let sqls: Vec<String> = (0..6).map(|i| format!("SELECT {}::int4 + $1", i)).collect();
    let p: Vec<(&str, &[&dyn ToSql])> = sqls
        .iter()
        .map(|s| (s.as_str(), &[&1i32 as &dyn ToSql][..]))
        .collect();
    for _ in 0..3 {
        let res = conn.pipeline(&p).unwrap();
        for (i, r) in res.iter().enumerate() {
            assert_eq!(r[0].get(0).unwrap(), PgValue::Int4(i as i32 + 1));
        }
    }
    assert!(conn.cached_statements() <= 2);
    // Evicted statements are closed on the server.
    let rows = conn
        .query_simple("SELECT count(*) FROM pg_prepared_statements")
        .unwrap();
    let open: i64 = rows[0].get_typed(0).unwrap();
    assert!(open <= 2 + 6, "{} statements left open", open);
    conn.query("SELECT 1::int4", &[]).unwrap();
    let rows = conn
        .query_simple("SELECT count(*) FROM pg_prepared_statements")
        .unwrap();
    let open: i64 = rows[0].get_typed(0).unwrap();
    assert!(open <= 3, "{} statements left open", open);
}

// ─── Connection handling ─────────────────────────────────────────────────────

#[test]
fn test_client_encoding_change_is_rejected() {
    let Some(mut conn) = connect() else { return };
    assert_eq!(conn.server_param("client_encoding"), Some("UTF8"));
    assert_eq!(
        conn.server_param("DateStyle").map(|s| s.starts_with("ISO")),
        Some(true)
    );
    let err = conn
        .query_simple("SET client_encoding = 'LATIN1'")
        .unwrap_err();
    assert!(matches!(err, PgError::Protocol(_)), "{:?}", err);
    assert!(conn.is_broken());
}

#[test]
fn test_poll_notification_reports_terminated_session() {
    let Some(mut conn) = connect() else { return };
    let Some(mut admin) = connect() else { return };
    conn.listen("chopin_live_poll").unwrap();
    let pid = conn.process_id();
    admin
        .query("SELECT pg_terminate_backend($1)", &[&pid])
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let err = loop {
        match conn.poll_notification() {
            Ok(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            Ok(_) => panic!("termination not reported"),
            Err(e) => break e,
        }
    };
    assert!(conn.is_broken(), "{:?}", err);
}

#[test]
fn test_localhost_connects_whatever_address_family_answers() {
    if !matches!(host().as_str(), "127.0.0.1" | "localhost" | "::1") {
        return;
    }
    if connect().is_none() {
        return;
    }
    let mut cfg = pg_config("postgres");
    cfg.host = "localhost".to_string();
    let conn = PgConnection::connect(&cfg);
    assert!(conn.is_ok(), "{:?}", conn.err());
}

/// Percent-encode every byte that is not ASCII alphanumeric.
fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() {
                (b as char).to_string()
            } else {
                format!("%{:02X}", b)
            }
        })
        .collect()
}

#[test]
fn test_non_ascii_user_password_and_database() {
    let Some(mut admin) = connect() else { return };
    let pid = std::process::id();
    let role = format!("usér_ü_{}", pid);
    let db = format!("dé_日本_{}", pid);
    let password = "pässwörd-é€";
    let role_q = quote_ident(&role).unwrap();
    let db_q = quote_ident(&db).unwrap();
    let cleanup = |admin: &mut PgConnection| {
        let _ = admin.execute_batch(&format!("DROP DATABASE IF EXISTS {}", db_q));
        let _ = admin.execute_batch(&format!("DROP ROLE IF EXISTS {}", role_q));
    };
    cleanup(&mut admin);
    if admin
        .execute_batch(&format!(
            "CREATE ROLE {} LOGIN PASSWORD '{}'",
            role_q, password
        ))
        .is_err()
    {
        return; // no CREATEROLE privilege
    }
    admin
        .execute_batch(&format!("CREATE DATABASE {} OWNER {}", db_q, role_q))
        .unwrap();

    let authority = match host().contains(':') {
        true => format!("[{}]:{}", host(), port()),
        false => format!("{}:{}", host(), port()),
    };
    let urls = [
        format!(
            "postgres://{}:{}@{}/{}",
            url_encode(&role),
            url_encode(password),
            authority,
            url_encode(&db)
        ),
        format!("postgres://{}:{}@{}/{}", role, password, authority, db),
    ];
    let result = std::panic::catch_unwind(|| {
        for url in &urls {
            let cfg = PgConfig::from_url(url).unwrap();
            assert_eq!(cfg.user, role);
            assert_eq!(cfg.password, password);
            assert_eq!(cfg.database, db);
            let mut conn = PgConnection::connect(&cfg).unwrap();
            let rows = conn
                .query("SELECT current_user::text, current_database()::text", &[])
                .unwrap();
            assert_eq!(rows[0].get_typed::<String>(0).unwrap(), role);
            assert_eq!(rows[0].get_typed::<String>(1).unwrap(), db);
        }
    });
    cleanup(&mut admin);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}

#[test]
fn test_numeric_type_oid_constants() {
    // Guard the OIDs the decoder relies on against typos.
    let Some(mut conn) = connect() else { return };
    let rows = conn
        .query_simple(
            "SELECT 'name'::regtype::oid, 'bpchar'::regtype::oid, 'unknown'::regtype::oid",
        )
        .unwrap();
    let got: Vec<u32> = (0..3).map(|i| rows[0].get_typed(i).unwrap()).collect();
    assert_eq!(got, vec![oid::NAME, oid::BPCHAR, oid::UNKNOWN]);
}
