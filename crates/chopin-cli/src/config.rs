use anyhow::Result;
use serde::Deserialize;
use std::path::Path;

/// Top-level Chopin.toml configuration
#[derive(Debug, Deserialize, Clone)]
pub struct ChopinConfig {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub database: DatabaseConfig,
}

#[derive(Debug, Deserialize, Clone)]
pub struct ServerConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    #[allow(dead_code)]
    pub workers: usize, // 0 = auto-detect
}

#[derive(Debug, Deserialize, Clone)]
pub struct DatabaseConfig {
    #[serde(default = "default_db_url")]
    pub url: String,
    #[serde(default = "default_pool_size")]
    #[allow(dead_code)]
    pub pool_size: usize,
}

fn default_host() -> String {
    "0.0.0.0".to_string()
}
fn default_port() -> u16 {
    8080
}
fn default_db_url() -> String {
    "postgres://postgres:postgres@localhost:5432/postgres".to_string()
}
fn default_pool_size() -> usize {
    5
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            workers: 0,
        }
    }
}

impl Default for DatabaseConfig {
    fn default() -> Self {
        Self {
            url: default_db_url(),
            pool_size: default_pool_size(),
        }
    }
}

impl ChopinConfig {
    /// Load config from `Chopin.toml` in the given directory.
    /// Falls back to defaults if the file doesn't exist.
    /// Environment variables override file values.
    pub fn load(project_dir: &Path) -> Result<Self> {
        let config_path = project_dir.join("Chopin.toml");

        let mut config = if config_path.exists() {
            let content = std::fs::read_to_string(&config_path)?;
            let mut value: toml::Value = toml::from_str(&content)
                .map_err(|e| anyhow::anyhow!("{}: {e}", config_path.display()))?;
            // Interpolate `${VAR}` / `${VAR:-default}` inside string values only
            // (after parsing, so substituted text can never alter the TOML
            // structure, and comments are left alone).
            interpolate_value(&mut value)
                .map_err(|e| anyhow::anyhow!("{}: {e}", config_path.display()))?;
            value
                .try_into()
                .map_err(|e| anyhow::anyhow!("{}: {e}", config_path.display()))?
        } else {
            ChopinConfig {
                server: ServerConfig::default(),
                database: DatabaseConfig::default(),
            }
        };

        // Environment variables always override
        if let Ok(url) = std::env::var("DATABASE_URL") {
            config.database.url = url;
        }
        if let Ok(port) = std::env::var("PORT")
            && let Ok(p) = port.parse()
        {
            config.server.port = p;
        }
        if let Ok(host) = std::env::var("HOST") {
            config.server.host = host;
        }

        Ok(config)
    }
}

/// Recursively interpolate environment variables in every string of `value`.
fn interpolate_value(value: &mut toml::Value) -> Result<()> {
    match value {
        toml::Value::String(s) => *s = interpolate_env_vars(s)?,
        toml::Value::Array(items) => {
            for item in items {
                interpolate_value(item)?;
            }
        }
        toml::Value::Table(table) => {
            for (_, item) in table.iter_mut() {
                interpolate_value(item)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Expand environment variable references in a single pass:
///
/// - `${VAR}` — the value of `VAR`; an error if `VAR` is not set.
/// - `${VAR:-default}` — the value of `VAR`, or `default` when `VAR` is
///   unset or empty.
/// - `$${` — a literal `${`.
///
/// Substituted text is never re-scanned, so a value that itself contains
/// `${...}` is inserted verbatim.
fn interpolate_env_vars(input: &str) -> Result<String> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find("${") {
        // `$${` escapes a literal `${`.
        if pos > 0 && rest.as_bytes()[pos - 1] == b'$' {
            out.push_str(&rest[..pos - 1]);
            out.push_str("${");
            rest = &rest[pos + 2..];
            continue;
        }
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 2..];
        let end = after
            .find('}')
            .ok_or_else(|| anyhow::anyhow!("unterminated `${{` in `{input}`"))?;
        let spec = &after[..end];
        let (name, default) = match spec.split_once(":-") {
            Some((name, default)) => (name, Some(default)),
            None => (spec, None),
        };
        let valid_name = !name.is_empty()
            && !name.starts_with(|c: char| c.is_ascii_digit())
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid_name {
            anyhow::bail!("invalid environment variable reference `${{{spec}}}`");
        }
        match (std::env::var(name), default) {
            (Ok(v), Some(d)) if v.is_empty() => out.push_str(d),
            (Ok(v), _) => out.push_str(&v),
            (Err(_), Some(d)) => out.push_str(d),
            (Err(std::env::VarError::NotPresent), None) => anyhow::bail!(
                "environment variable `{name}` is not set (use `${{{name}:-default}}` to provide a fallback)"
            ),
            (Err(std::env::VarError::NotUnicode(_)), None) => {
                anyhow::bail!("environment variable `{name}` is not valid UTF-8")
            }
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Mutex to serialize tests that depend on environment variables.
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn test_default_config() {
        let config = ChopinConfig {
            server: ServerConfig::default(),
            database: DatabaseConfig::default(),
        };
        assert_eq!(config.server.port, 8080);
        assert_eq!(config.server.host, "0.0.0.0");
        assert_eq!(config.database.pool_size, 5);
    }

    #[test]
    fn test_parse_toml() {
        let toml_str = r#"
[server]
host = "127.0.0.1"
port = 3000

[database]
url = "postgres://user:pass@db:5432/mydb"
pool_size = 10
"#;
        let config: ChopinConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.server.port, 3000);
        assert_eq!(config.database.pool_size, 10);
    }

    #[test]
    fn test_interpolate_env_vars() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe { std::env::set_var("TEST_CHOPIN_VAR", "hello") };
        let result = interpolate_env_vars("value = \"${TEST_CHOPIN_VAR}\"").unwrap();
        assert_eq!(result, "value = \"hello\"");
        unsafe { std::env::remove_var("TEST_CHOPIN_VAR") };
    }

    #[test]
    fn test_interpolate_missing_var_is_an_error() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe { std::env::remove_var("CHOPIN_DEFINITELY_NOT_SET_XYZ") };
        let err = interpolate_env_vars("x=${CHOPIN_DEFINITELY_NOT_SET_XYZ}").unwrap_err();
        assert!(
            err.to_string().contains("CHOPIN_DEFINITELY_NOT_SET_XYZ"),
            "error should name the variable: {err}"
        );
    }

    #[test]
    fn test_interpolate_default_value() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe {
            std::env::remove_var("CHOPIN_UNSET_WITH_DEFAULT");
            std::env::set_var("CHOPIN_EMPTY_WITH_DEFAULT", "");
            std::env::set_var("CHOPIN_SET_WITH_DEFAULT", "real");
        }
        assert_eq!(
            interpolate_env_vars("${CHOPIN_UNSET_WITH_DEFAULT:-postgres://localhost/db}").unwrap(),
            "postgres://localhost/db"
        );
        assert_eq!(
            interpolate_env_vars("${CHOPIN_EMPTY_WITH_DEFAULT:-fallback}").unwrap(),
            "fallback"
        );
        assert_eq!(
            interpolate_env_vars("${CHOPIN_SET_WITH_DEFAULT:-fallback}").unwrap(),
            "real"
        );
        unsafe {
            std::env::remove_var("CHOPIN_EMPTY_WITH_DEFAULT");
            std::env::remove_var("CHOPIN_SET_WITH_DEFAULT");
        }
    }

    #[test]
    fn test_interpolate_is_single_pass() {
        let _guard = ENV_LOCK.lock().unwrap();
        // A value containing its own reference used to loop forever.
        unsafe { std::env::set_var("CHOPIN_SELF_REF", "a${CHOPIN_SELF_REF}b") };
        let result = interpolate_env_vars("${CHOPIN_SELF_REF}").unwrap();
        assert_eq!(result, "a${CHOPIN_SELF_REF}b");
        unsafe { std::env::remove_var("CHOPIN_SELF_REF") };
    }

    #[test]
    fn test_interpolate_escape_and_errors() {
        assert_eq!(interpolate_env_vars("p@$${x}").unwrap(), "p@${x}");
        assert_eq!(
            interpolate_env_vars("no vars $HOME").unwrap(),
            "no vars $HOME"
        );
        assert!(interpolate_env_vars("${UNTERMINATED").is_err());
        assert!(interpolate_env_vars("${}").is_err());
        assert!(interpolate_env_vars("${1BAD}").is_err());
        assert!(interpolate_env_vars("${BAD-NAME}").is_err());
    }

    #[test]
    fn test_load_interpolates_string_values_only() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe {
            std::env::remove_var("DATABASE_URL");
            // TOML metacharacters in a value must not break or alter parsing.
            std::env::set_var("CHOPIN_TEST_DB_PASS", "p\"w@d]");
        }
        let dir = tempfile::tempdir().unwrap();
        let toml_content = "# ${CHOPIN_NOT_SET_IN_COMMENT} is ignored in comments\n\
                            [database]\n\
                            url = \"postgres://u:${CHOPIN_TEST_DB_PASS}@h/db\"\n";
        std::fs::write(dir.path().join("Chopin.toml"), toml_content).unwrap();
        let config = ChopinConfig::load(dir.path()).unwrap();
        assert_eq!(config.database.url, "postgres://u:p\"w@d]@h/db");
        unsafe { std::env::remove_var("CHOPIN_TEST_DB_PASS") };
    }

    #[test]
    fn test_load_errors_on_unset_variable() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe { std::env::remove_var("CHOPIN_TEST_UNSET_DB") };
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Chopin.toml"),
            "[database]\nurl = \"${CHOPIN_TEST_UNSET_DB}\"\n",
        )
        .unwrap();
        let err = ChopinConfig::load(dir.path()).unwrap_err();
        assert!(err.to_string().contains("CHOPIN_TEST_UNSET_DB"), "{err}");
    }

    #[test]
    fn test_interpolate_multiple_vars() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe {
            std::env::set_var("CHOPIN_TEST_HOST", "myhost");
            std::env::set_var("CHOPIN_TEST_PORT", "9999");
        }
        let tpl = "${CHOPIN_TEST_HOST}:${CHOPIN_TEST_PORT}";
        let result = interpolate_env_vars(tpl).unwrap();
        assert_eq!(result, "myhost:9999");
        unsafe {
            std::env::remove_var("CHOPIN_TEST_HOST");
            std::env::remove_var("CHOPIN_TEST_PORT");
        }
    }

    #[test]
    fn test_server_config_default_fields() {
        let s = ServerConfig::default();
        assert_eq!(s.host, "0.0.0.0");
        assert_eq!(s.port, 8080);
        assert_eq!(s.workers, 0);
    }

    #[test]
    fn test_database_config_default_fields() {
        let d = DatabaseConfig::default();
        assert!(
            d.url.contains("5432"),
            "default url should include PG port 5432"
        );
        assert_eq!(d.pool_size, 5);
    }

    #[test]
    fn test_load_defaults_when_no_toml_file() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe { std::env::remove_var("PORT") };
        let dir = tempfile::tempdir().unwrap();
        // No Chopin.toml in this directory
        let config = ChopinConfig::load(dir.path()).unwrap();
        assert_eq!(config.server.port, 8080);
        assert_eq!(config.server.host, "0.0.0.0");
    }

    #[test]
    fn test_load_from_toml_file() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe { std::env::remove_var("PORT") };
        let dir = tempfile::tempdir().unwrap();
        let toml_content = "[server]\nport = 4000\n[database]\npool_size = 20\n";
        std::fs::write(dir.path().join("Chopin.toml"), toml_content).unwrap();
        let config = ChopinConfig::load(dir.path()).unwrap();
        assert_eq!(config.server.port, 4000);
        assert_eq!(config.database.pool_size, 20);
    }

    #[test]
    fn test_env_var_overrides_port() {
        let _guard = ENV_LOCK.lock().unwrap();
        unsafe { std::env::set_var("PORT", "7777") };
        let dir = tempfile::tempdir().unwrap();
        let config = ChopinConfig::load(dir.path()).unwrap();
        assert_eq!(config.server.port, 7777);
        unsafe { std::env::remove_var("PORT") };
    }
}
