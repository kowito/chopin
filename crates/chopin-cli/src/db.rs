//! `chopin db shell | dump | restore` — thin wrappers around `psql` / `pg_dump`.
//!
//! Connection parameters are handed to the tools through the libpq
//! environment (`PGHOST`, `PGPORT`, `PGUSER`, `PGDATABASE`, `PGPASSWORD`, …)
//! instead of a connection-URL argument, so the password never shows up in
//! the process list (`ps`, `/proc/<pid>/cmdline`).
use anyhow::{Result, anyhow};
use chopin_pg::PgConfig;
use std::process::Command;

/// URL query parameters forwarded to libpq, with their environment variable.
const QUERY_PARAM_ENV: &[(&str, &str)] = &[
    ("password", "PGPASSWORD"),
    ("sslmode", "PGSSLMODE"),
    ("sslrootcert", "PGSSLROOTCERT"),
    ("sslcert", "PGSSLCERT"),
    ("sslkey", "PGSSLKEY"),
    ("sslcrl", "PGSSLCRL"),
    ("sslnegotiation", "PGSSLNEGOTIATION"),
    ("channel_binding", "PGCHANNELBINDING"),
    ("gssencmode", "PGGSSENCMODE"),
    ("connect_timeout", "PGCONNECT_TIMEOUT"),
    ("application_name", "PGAPPNAME"),
    ("options", "PGOPTIONS"),
    ("target_session_attrs", "PGTARGETSESSIONATTRS"),
];

/// Build a `Command` for a libpq tool (`psql`, `pg_dump`, …) connected to
/// the database described by `db_url`, without putting any part of the URL
/// on the command line.
pub fn pg_tool_command(program: &str, db_url: &str) -> Result<Command> {
    let cfg = PgConfig::from_url(db_url).map_err(|e| anyhow!("invalid database URL: {e}"))?;

    let mut cmd = Command::new(program);
    let host = cfg.socket_dir.clone().unwrap_or_else(|| cfg.host.clone());
    cmd.env("PGHOST", host)
        .env("PGPORT", cfg.port.to_string())
        .env("PGDATABASE", &cfg.database);
    if !cfg.user.is_empty() {
        cmd.env("PGUSER", &cfg.user);
    }
    if !cfg.password.as_str().is_empty() {
        cmd.env("PGPASSWORD", cfg.password.as_str());
    }

    if let Some((_, query)) = db_url.split_once('?') {
        for param in query.split('&') {
            let Some((key, value)) = param.split_once('=') else {
                continue;
            };
            if let Some((_, env)) = QUERY_PARAM_ENV.iter().find(|(k, _)| *k == key) {
                cmd.env(env, percent_decode(value));
            }
        }
    }
    Ok(cmd)
}

/// Decode `%XX` escapes (invalid escapes are kept verbatim).
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = input.get(i + 1..i + 3)
            && hex.bytes().all(|b| b.is_ascii_hexdigit())
            && let Ok(b) = u8::from_str_radix(hex, 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn env_of<'a>(cmd: &'a Command, key: &str) -> Option<&'a OsStr> {
        cmd.get_envs()
            .find(|(k, _)| *k == OsStr::new(key))
            .and_then(|(_, v)| v)
    }

    #[test]
    fn password_goes_to_env_not_argv() {
        let mut cmd =
            pg_tool_command("psql", "postgres://alice:s3cr%40t@db.internal:6543/app").unwrap();
        cmd.arg("-f").arg("dump.sql");

        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy()).collect();
        assert_eq!(args, ["-f", "dump.sql"]);
        assert!(args.iter().all(|a| !a.contains("s3cr")));

        assert_eq!(env_of(&cmd, "PGPASSWORD"), Some(OsStr::new("s3cr@t")));
        assert_eq!(env_of(&cmd, "PGHOST"), Some(OsStr::new("db.internal")));
        assert_eq!(env_of(&cmd, "PGPORT"), Some(OsStr::new("6543")));
        assert_eq!(env_of(&cmd, "PGUSER"), Some(OsStr::new("alice")));
        assert_eq!(env_of(&cmd, "PGDATABASE"), Some(OsStr::new("app")));
    }

    #[test]
    fn query_parameters_are_forwarded() {
        let cmd = pg_tool_command(
            "pg_dump",
            "postgres://u:p@h/db?sslmode=require&sslrootcert=%2Fetc%2Fca.pem&application_name=chopin",
        )
        .unwrap();
        assert_eq!(env_of(&cmd, "PGSSLMODE"), Some(OsStr::new("require")));
        assert_eq!(
            env_of(&cmd, "PGSSLROOTCERT"),
            Some(OsStr::new("/etc/ca.pem"))
        );
        assert_eq!(env_of(&cmd, "PGAPPNAME"), Some(OsStr::new("chopin")));
        assert_eq!(cmd.get_args().count(), 0);
    }

    #[test]
    fn unix_socket_host() {
        let cmd = pg_tool_command("psql", "postgres://u@%2Fvar%2Frun%2Fpostgresql/db").unwrap();
        assert_eq!(
            env_of(&cmd, "PGHOST"),
            Some(OsStr::new("/var/run/postgresql"))
        );
        assert_eq!(env_of(&cmd, "PGPASSWORD"), None);
    }

    #[test]
    fn rejects_invalid_url() {
        assert!(pg_tool_command("psql", "mysql://u:p@h/db").is_err());
    }
}
