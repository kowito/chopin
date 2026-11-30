//! Project scaffolding and code generators (`chopin new`, `chopin generate …`).
//!
//! Every template here targets the framework crates released together with
//! this CLI (`chopin-core`, `chopin-macros`, `chopin-pg`, `chopin-orm`,
//! `chopin-auth`), and the end-to-end test in `tests/generated_project.rs`
//! runs `cargo check` on a project produced by all generators.
use anyhow::{Context as _, Result, bail};
use colored::*;
use std::fs;
use std::path::Path;

/// Version requirement for the chopin crates in generated projects. The CLI
/// is released in lockstep with the framework crates.
const CHOPIN_VERSION: &str = env!("CARGO_PKG_VERSION");

// ─── Name validation ────────────────────────────────────────────────────────

/// Rust strict and reserved keywords (2024 edition).
const RUST_KEYWORDS: &[&str] = &[
    "abstract", "as", "async", "await", "become", "box", "break", "const", "continue", "crate",
    "do", "dyn", "else", "enum", "extern", "false", "final", "fn", "for", "gen", "if", "impl",
    "in", "let", "loop", "macro", "match", "mod", "move", "mut", "override", "priv", "pub", "ref",
    "return", "self", "Self", "static", "struct", "super", "trait", "true", "try", "type",
    "typeof", "unsafe", "unsized", "use", "virtual", "where", "while", "yield",
];

/// PostgreSQL reserved key words, which cannot be used as unquoted column or
/// table names (the ORM does not quote identifiers).
#[rustfmt::skip]
const SQL_RESERVED: &[&str] = &[
    "all", "analyse", "analyze", "and", "any", "array", "as", "asc", "asymmetric",
    "authorization", "binary", "both", "case", "cast", "check", "collate", "collation", "column",
    "concurrently", "constraint", "create", "cross", "current_catalog", "current_date",
    "current_role", "current_schema", "current_time", "current_timestamp", "current_user",
    "default", "deferrable", "desc", "distinct", "do", "else", "end", "except", "false", "fetch",
    "for", "foreign", "freeze", "from", "full", "grant", "group", "having", "ilike", "in",
    "initially", "inner", "intersect", "into", "is", "isnull", "join", "lateral", "leading",
    "left", "like", "limit", "localtime", "localtimestamp", "natural", "not", "notnull", "null",
    "offset", "on", "only", "or", "order", "outer", "overlaps", "placing", "primary",
    "references", "returning", "right", "select", "session_user", "similar", "some",
    "symmetric", "system_user", "table", "tablesample", "then", "to", "trailing", "true", "union",
    "unique", "user", "using", "variadic", "verbose", "when", "where", "window", "with",
];

fn is_lower_snake(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Validate a name used as a Rust module / function name and a path segment
/// (app names, handler names).
fn validate_module_name(kind: &str, name: &str) -> Result<()> {
    if !is_lower_snake(name) {
        bail!(
            "invalid {kind} name '{name}': use lowercase snake_case (a-z, 0-9, '_'), starting with a letter"
        );
    }
    if RUST_KEYWORDS.contains(&name) {
        bail!("invalid {kind} name '{name}': it is a Rust keyword");
    }
    Ok(())
}

/// Names derived from a model name given on the command line.
struct ModelNames {
    /// `BlogPost`
    struct_name: String,
    /// `blog_post` (module / file name)
    snake: String,
    /// `blog_posts`
    table: String,
}

fn model_names(name: &str) -> Result<ModelNames> {
    let valid = name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid {
        bail!(
            "invalid model name '{name}': use PascalCase or snake_case ASCII letters and digits (e.g. Post, BlogPost)"
        );
    }
    let struct_name = to_pascal_case(name);
    let snake = to_snake_case(&struct_name);
    let table = format!("{snake}s");
    if RUST_KEYWORDS.contains(&struct_name.as_str()) || RUST_KEYWORDS.contains(&snake.as_str()) {
        bail!("invalid model name '{name}': '{struct_name}' / '{snake}' is a Rust keyword");
    }
    if SQL_RESERVED.contains(&table.as_str()) {
        bail!("invalid model name '{name}': table name '{table}' is a reserved SQL word");
    }
    Ok(ModelNames {
        struct_name,
        snake,
        table,
    })
}

/// Convert snake_case to PascalCase
fn to_pascal_case(s: &str) -> String {
    s.split('_')
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                None => String::new(),
                Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
            }
        })
        .collect()
}

/// Convert PascalCase to snake_case (`BlogPost` → `blog_post`,
/// `HTTPServer` → `http_server`).
fn to_snake_case(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len() + 4);
    for (i, &c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase() && i > 0 {
            let prev = chars[i - 1];
            let next_is_lower = chars.get(i + 1).is_some_and(|n| n.is_ascii_lowercase());
            if prev.is_ascii_lowercase()
                || prev.is_ascii_digit()
                || (prev.is_ascii_uppercase() && next_is_lower)
            {
                out.push('_');
            }
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

// ─── Field definitions ──────────────────────────────────────────────────────

/// A `name:type` field definition.
#[derive(Debug, Clone, PartialEq)]
struct Field {
    name: String,
    /// Rust type without `Option<…>` (`String`, `i32`, …).
    inner_ty: &'static str,
    optional: bool,
    /// SQL column type including constraints (`TEXT NOT NULL`).
    sql_ty: String,
}

impl Field {
    /// Full Rust type of the model field.
    fn rust_ty(&self) -> String {
        if self.optional {
            format!("Option<{}>", self.inner_ty)
        } else {
            self.inner_ty.to_string()
        }
    }
}

const SUPPORTED_TYPES: &str = "string|text, i32|int|integer, i64|bigint, f32|float|real, f64|double, bool|boolean \
     (append '?' for a nullable column, e.g. text?)";

/// Map a shorthand type name to (Rust type, SQL type, SQL default).
fn map_base_type(t: &str) -> Option<(&'static str, &'static str, Option<&'static str>)> {
    Some(match t {
        "string" | "String" | "text" => ("String", "TEXT", None),
        "i32" | "int" | "integer" => ("i32", "INTEGER", None),
        "i64" | "bigint" => ("i64", "BIGINT", None),
        "f32" | "float" | "real" => ("f32", "REAL", None),
        "f64" | "double" => ("f64", "DOUBLE PRECISION", None),
        "bool" | "boolean" => ("bool", "BOOLEAN", Some("false")),
        _ => return None,
    })
}

fn parse_fields(defs: &[String]) -> Result<Vec<Field>> {
    if defs.is_empty() {
        bail!("at least one field (name:type) is required");
    }
    let mut fields: Vec<Field> = Vec::with_capacity(defs.len());
    for def in defs {
        let Some((name, ty)) = def.split_once(':') else {
            bail!("invalid field definition '{def}': expected name:type");
        };
        let valid_name = name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
            && name != "_"
            && name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
        if !valid_name {
            bail!("invalid field name '{name}': use lowercase snake_case (a-z, 0-9, '_')");
        }
        if RUST_KEYWORDS.contains(&name) {
            bail!("invalid field name '{name}': it is a Rust keyword");
        }
        if SQL_RESERVED.contains(&name) {
            bail!("invalid field name '{name}': it is a reserved SQL word");
        }
        if name == "id" {
            bail!("field 'id' is generated automatically (SERIAL primary key); remove it");
        }
        if fields.iter().any(|f| f.name == name) {
            bail!("duplicate field '{name}'");
        }

        let (base, optional) = match ty.strip_suffix('?') {
            Some(base) => (base, true),
            None => (ty, false),
        };
        let Some((inner_ty, sql_base, default)) = map_base_type(base) else {
            bail!("unknown type '{ty}' for field '{name}'. Supported: {SUPPORTED_TYPES}");
        };
        let sql_ty = match (optional, default) {
            (true, _) => sql_base.to_string(),
            (false, Some(d)) => format!("{sql_base} NOT NULL DEFAULT {d}"),
            (false, None) => format!("{sql_base} NOT NULL"),
        };
        fields.push(Field {
            name: name.to_string(),
            inner_ty,
            optional,
            sql_ty,
        });
    }
    Ok(fields)
}

// ─── Project file helpers ───────────────────────────────────────────────────

/// Is `line` the TOML table header `[name]` (optionally followed by a comment)?
fn is_table_header(line: &str, name: &str) -> bool {
    line.trim()
        .strip_prefix(&format!("[{name}]"))
        .is_some_and(|rest| rest.trim().is_empty() || rest.trim_start().starts_with('#'))
}

/// Add any missing `[dependencies]` to the project's Cargo.toml.
/// `deps` is a list of (crate name, TOML value).
fn ensure_dependencies(project_dir: &Path, deps: &[(&str, String)]) -> Result<()> {
    let path = project_dir.join("Cargo.toml");
    if !path.is_file() {
        return Ok(());
    }
    let original = fs::read_to_string(&path)?;
    let parsed: toml::Table = original
        .parse()
        .with_context(|| format!("parsing {}", path.display()))?;
    let existing = parsed.get("dependencies").and_then(|d| d.as_table());
    let missing: Vec<&(&str, String)> = deps
        .iter()
        .filter(|(name, _)| !existing.is_some_and(|t| t.contains_key(*name)))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let new_lines: Vec<String> = missing.iter().map(|(n, v)| format!("{n} = {v}")).collect();

    let lines: Vec<&str> = original.lines().collect();
    let updated = match lines
        .iter()
        .position(|l| is_table_header(l, "dependencies"))
    {
        Some(header) => {
            let mut end = lines[header + 1..]
                .iter()
                .position(|l| l.trim_start().starts_with('['))
                .map_or(lines.len(), |p| header + 1 + p);
            while end > header + 1 && lines[end - 1].trim().is_empty() {
                end -= 1;
            }
            let mut out: Vec<String> = lines[..end].iter().map(|s| s.to_string()).collect();
            out.extend(new_lines);
            out.extend(lines[end..].iter().map(|s| s.to_string()));
            out.join("\n") + "\n"
        }
        None if existing.is_none() => format!(
            "{}\n\n[dependencies]\n{}\n",
            original.trim_end(),
            new_lines.join("\n")
        ),
        None => bail!(
            "could not locate the [dependencies] table in Cargo.toml; please add:\n{}",
            new_lines.join("\n")
        ),
    };
    updated
        .parse::<toml::Table>()
        .context("internal error: updated Cargo.toml is not valid TOML")?;
    fs::write(&path, updated)?;
    for (name, _) in missing {
        println!("  Added dependency {} to Cargo.toml", name.cyan());
    }
    Ok(())
}

fn chopin_dep(name: &'static str) -> (&'static str, String) {
    (name, format!("\"{CHOPIN_VERSION}\""))
}

fn serde_deps() -> [(&'static str, String); 2] {
    [
        (
            "serde",
            r#"{ version = "1.0", features = ["derive"] }"#.to_string(),
        ),
        ("serde_json", r#""1.0""#.to_string()),
    ]
}

/// Append `pub mod <module>;` to `mod_file` (creating it) unless declared.
fn register_module(mod_file: &Path, module: &str) -> Result<()> {
    let content = if mod_file.exists() {
        fs::read_to_string(mod_file)?
    } else {
        String::new()
    };
    let declared = content.lines().any(|l| {
        let l = l.trim();
        l == format!("pub mod {module};") || l == format!("mod {module};")
    });
    if declared {
        return Ok(());
    }
    let mut updated = content;
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    updated.push_str(&format!("pub mod {module};\n"));
    if let Some(parent) = mod_file.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(mod_file, updated)?;
    Ok(())
}

/// Make sure the crate root (`src/main.rs` or `src/lib.rs`) declares
/// `mod <module>;`.
fn ensure_crate_module(project_dir: &Path, module: &str) -> Result<()> {
    let Some(root) = ["src/main.rs", "src/lib.rs"]
        .iter()
        .map(|p| project_dir.join(p))
        .find(|p| p.is_file())
    else {
        return Ok(());
    };
    let content = fs::read_to_string(&root)?;
    let is_mod_decl = |l: &str| {
        let l = l.trim_end();
        (l.starts_with("mod ") || l.starts_with("pub mod ")) && l.ends_with(';')
    };
    if content.lines().any(|l| {
        let l = l.trim();
        l == format!("mod {module};") || l == format!("pub mod {module};")
    }) {
        return Ok(());
    }
    let lines: Vec<&str> = content.lines().collect();
    // After the last top-level `mod x;`, else after leading inner attributes / docs.
    let insert_at = match lines.iter().rposition(|l| is_mod_decl(l)) {
        Some(i) => i + 1,
        None => lines
            .iter()
            .position(|l| !(l.starts_with("#!") || l.starts_with("//!")))
            .unwrap_or(lines.len()),
    };
    let mut out: Vec<String> = lines.iter().map(|s| s.to_string()).collect();
    out.insert(insert_at, format!("mod {module};"));
    fs::write(&root, out.join("\n") + "\n")?;
    Ok(())
}

/// Header of generated handler files.
const HANDLERS_ALLOW: &str = "\
// Handlers return `Result<Response, Response>` so `?` can short-circuit with
// an error response; the large `Err` type is intended.
#![allow(clippy::result_large_err)]
";

/// Shared `json()` / `fail()` helpers emitted into generated handler files.
fn handler_helpers(error_type: &str, log_tag: &str, server_side: &str) -> String {
    format!(
        r#"/// Serialize `value` as a JSON response with the given status.
fn json<T: Serialize>(status: u16, value: &T) -> Response {{
    match serde_json::to_vec(value) {{
        Ok(body) => {{
            let mut res = Response::json_bytes(body);
            res.status = status;
            res
        }}
        Err(_) => Response::server_error(),
    }}
}}

/// Turn a service error into a JSON error response. Server-side failures are
/// logged and reported without details.
fn fail(e: {error_type}) -> Response {{
    let message = if matches!(e, {server_side}) {{
        eprintln!("[{log_tag}] {{e}}");
        "internal server error".to_string()
    }} else {{
        e.to_string()
    }};
    let status = Response::from(e).status;
    json(status, &serde_json::json!({{ "error": message }}))
}}
"#
    )
}

/// `CREATE TABLE` / `DROP TABLE` statements for a model.
fn table_sql(table: &str, fields: &[Field]) -> (String, String) {
    let mut up = format!("CREATE TABLE {table} (\n    id SERIAL PRIMARY KEY");
    for f in fields {
        up.push_str(&format!(",\n    {} {}", f.name, f.sql_ty));
    }
    up.push_str("\n);\n");
    (up, format!("DROP TABLE {table};\n"))
}

/// `#[derive(Model)]` struct for `names` with `fields`.
fn model_struct(names: &ModelNames, fields: &[Field]) -> String {
    let field_decls: String = fields
        .iter()
        .map(|f| format!("    pub {}: {},\n", f.name, f.rust_ty()))
        .collect();
    format!(
        r#"#[derive(Debug, Clone, Model, Serialize, Deserialize)]
#[model(table_name = "{table}")]
pub struct {name} {{
    #[model(primary_key)]
    pub id: i32,
{field_decls}}}

impl chopin_orm::Validate for {name} {{}}
"#,
        table = names.table,
        name = names.struct_name,
    )
}

// ─── chopin new ─────────────────────────────────────────────────────────────

/// Create a new project directory `parent/name`.
pub fn create_project(parent: &Path, name: &str) -> Result<()> {
    let valid = name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !valid {
        bail!(
            "invalid project name '{name}': use ASCII letters, digits, '-' and '_', starting with a letter"
        );
    }
    if RUST_KEYWORDS.contains(&name.replace('-', "_").as_str()) {
        bail!("invalid project name '{name}': it is a Rust keyword");
    }

    let path = parent.join(name);
    if path.exists() {
        bail!("Directory already exists: {}", name);
    }
    fs::create_dir_all(path.join("src/apps"))?;

    let cargo_toml = format!(
        r#"[package]
name = "{name}"
version = "0.1.0"
edition = "2024"

[dependencies]
chopin-core = "{v}"
chopin-macros = "{v}"
chopin-orm = "{v}"
chopin-pg = "{v}"
serde = {{ version = "1.0", features = ["derive"] }}
serde_json = "1.0"
"#,
        v = CHOPIN_VERSION
    );
    fs::write(path.join("Cargo.toml"), cargo_toml)?;

    let main_rs = r#"use chopin_core::Chopin;

mod apps;

fn main() {
    println!("🎹 Starting {} server on 0.0.0.0:8080", env!("CARGO_PKG_NAME"));

    Chopin::new()
        // Every worker thread owns its own PostgreSQL pool, used through
        // `chopin_pg::pool()` by generated services. Set DATABASE_URL to enable it.
        .with_worker_init(|| {
            if let Ok(url) = std::env::var("DATABASE_URL") {
                chopin_pg::init_pool(&url, 4).expect("failed to connect to DATABASE_URL");
            }
        })
        .mount_all_routes()
        .serve("0.0.0.0:8080")
        .unwrap();
}
"#;
    fs::write(path.join("src/main.rs"), main_rs)?;
    fs::write(
        path.join("src/apps/mod.rs"),
        "// App modules are registered here by `chopin generate`, e.g.:\n// pub mod todos;\n",
    )?;
    fs::write(path.join(".gitignore"), "/target\n")?;
    Ok(())
}

// ─── chopin generate app ────────────────────────────────────────────────────

/// Scaffold a new Chopin "App" module.
pub fn generate_app(project_dir: &Path, name: &str) -> Result<()> {
    validate_module_name("app", name)?;
    let app_dir = project_dir.join("src/apps").join(name);
    if app_dir.exists() {
        bail!("App '{}' already exists at {}", name, app_dir.display());
    }
    let type_name = to_pascal_case(name);

    ensure_dependencies(
        project_dir,
        &[
            chopin_dep("chopin-core"),
            chopin_dep("chopin-macros"),
            chopin_dep("chopin-pg"),
        ]
        .into_iter()
        .chain(serde_deps())
        .collect::<Vec<_>>(),
    )?;
    fs::create_dir_all(&app_dir)?;

    fs::write(
        app_dir.join("mod.rs"),
        "pub mod errors;\npub mod handlers;\npub mod models;\npub mod services;\n\n#[cfg(test)]\nmod tests;\n",
    )?;

    let models = format!(
        r#"use serde::{{Deserialize, Serialize}};

/// {name} data model.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct {type_name} {{
    pub id: i32,
    // Add your fields here
}}
"#
    );
    fs::write(app_dir.join("models.rs"), models)?;

    let services = format!(
        r#"use super::errors::{type_name}Error;
use super::models::{type_name};

/// List all {name} records.
pub fn list() -> Result<Vec<{type_name}>, {type_name}Error> {{
    // TODO: query the database, e.g. through chopin_pg::pool().
    Ok(Vec::new())
}}

/// Get a single {name} record by ID.
pub fn get_by_id(id: i32) -> Result<{type_name}, {type_name}Error> {{
    // TODO: query the database, e.g. through chopin_pg::pool().
    Err({type_name}Error::NotFound(id))
}}
"#
    );
    fs::write(app_dir.join("services.rs"), services)?;

    let errors = format!(
        r#"use chopin_macros::IntoResponse;

/// Domain errors for the `{name}` app. `#[derive(IntoResponse)]` maps each
/// variant to its HTTP status.
#[derive(Debug, IntoResponse)]
pub enum {type_name}Error {{
    #[status(404)]
    NotFound(i32),
    #[status(500)]
    Db(chopin_pg::PgError),
}}

impl std::fmt::Display for {type_name}Error {{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {{
        match self {{
            Self::NotFound(id) => write!(f, "{name} {{id}} not found"),
            Self::Db(e) => write!(f, "database error: {{e}}"),
        }}
    }}
}}

impl std::error::Error for {type_name}Error {{}}

impl From<chopin_pg::PgError> for {type_name}Error {{
    fn from(e: chopin_pg::PgError) -> Self {{
        Self::Db(e)
    }}
}}
"#
    );
    fs::write(app_dir.join("errors.rs"), errors)?;

    let helpers = handler_helpers(
        &format!("{type_name}Error"),
        name,
        &format!("{type_name}Error::Db(_)"),
    );
    let handlers = format!(
        r#"{HANDLERS_ALLOW}
use chopin_core::{{Context, Response}};
use chopin_macros::{{get, post}};
use serde::Serialize;

use super::errors::{type_name}Error;
use super::services;

{helpers}
/// List all {name} records.
#[get("/{name}")]
pub fn list(_ctx: Context) -> Result<Response, Response> {{
    let items = services::list().map_err(fail)?;
    Ok(json(200, &items))
}}

/// Get one {name} record.
#[get("/{name}/:id")]
pub fn get_by_id(ctx: Context) -> Result<Response, Response> {{
    let id: i32 = ctx.param_parse("id")?;
    let item = services::get_by_id(id).map_err(fail)?;
    Ok(json(200, &item))
}}

/// Create a {name} record.
#[post("/{name}")]
pub fn create(_ctx: Context) -> Response {{
    // TODO: parse the body with `ctx.body_json()?` and call a service function.
    Response::new(501)
}}
"#
    );
    fs::write(app_dir.join("handlers.rs"), handlers)?;

    let tests = r#"use super::services;

#[test]
fn get_by_id_reports_missing_records() {
    assert!(services::get_by_id(999).is_err());
}
"#;
    fs::write(app_dir.join("tests.rs"), tests)?;

    register_module(&project_dir.join("src/apps/mod.rs"), name)?;

    println!("{} Generated app: {}", "✓".green().bold(), name.cyan());
    println!("  Created: src/apps/{}/", name);
    println!("    ├── mod.rs       (module declarations)");
    println!("    ├── models.rs    (data structs)");
    println!("    ├── services.rs  (business logic)");
    println!("    ├── errors.rs    (domain errors)");
    println!("    ├── handlers.rs  (HTTP handlers)");
    println!("    └── tests.rs     (unit tests)");
    println!("  Registered: pub mod {name}; in src/apps/mod.rs");
    println!();
    println!(
        "  Routes are mounted automatically by {}.",
        "Chopin::new().mount_all_routes()".yellow()
    );

    Ok(())
}

// ─── chopin generate handler ────────────────────────────────────────────────

/// Scaffold a new handler function.
pub fn generate_handler(project_dir: &Path, app: &str, name: &str) -> Result<()> {
    validate_module_name("app", app)?;
    validate_module_name("handler", name)?;
    let handlers_path = project_dir.join("src/apps").join(app).join("handlers.rs");

    if !handlers_path.exists() {
        bail!("App '{}' does not exist or missing handlers.rs", app);
    }
    let mut content = fs::read_to_string(&handlers_path)?;
    if content.contains(&format!("fn {name}(")) {
        bail!(
            "handler '{name}' already exists in {}",
            handlers_path.display()
        );
    }

    // Fully-qualified paths, so this compiles whatever the file imports.
    let handler_content = format!(
        r#"
/// TODO: describe this endpoint.
#[chopin_core::get("/{app}/{name}")]
pub fn {name}(_ctx: chopin_core::Context) -> chopin_core::Response {{
    chopin_core::Response::text("Hello from {name}")
}}
"#
    );
    content.push_str(&handler_content);
    fs::write(&handlers_path, content)?;

    println!(
        "{} Appended handler {} to {}",
        "✓".green().bold(),
        name.cyan(),
        handlers_path.display().to_string().cyan()
    );

    Ok(())
}

// ─── chopin generate model ──────────────────────────────────────────────────

/// Generate a model struct + up/down migrations from field definitions.
///
/// Usage: `chopin generate model User name:string email:string age:i32`
pub fn generate_model(
    project_dir: &Path,
    name: &str,
    field_defs: &[String],
    force: bool,
) -> Result<()> {
    let names = model_names(name)?;
    let fields = parse_fields(field_defs)?;

    let models_path = project_dir.join(format!("src/models/{}.rs", names.snake));
    if models_path.exists() && !force {
        bail!(
            "{} already exists; pass --force to overwrite it",
            models_path.display()
        );
    }

    ensure_dependencies(
        project_dir,
        &[chopin_dep("chopin-orm"), chopin_dep("chopin-pg")]
            .into_iter()
            .chain(serde_deps())
            .collect::<Vec<_>>(),
    )?;

    let model_code = format!(
        "use chopin_orm::Model;\nuse serde::{{Deserialize, Serialize}};\n\n{}",
        model_struct(&names, &fields)
    );
    fs::create_dir_all(models_path.parent().unwrap())?;
    fs::write(&models_path, &model_code)?;
    register_module(&project_dir.join("src/models/mod.rs"), &names.snake)?;
    ensure_crate_module(project_dir, "models")?;

    let (migration_name, migration_dir) =
        crate::migrations::create_migration_dir(project_dir, &format!("create_{}", names.table))?;
    let (up_sql, down_sql) = table_sql(&names.table, &fields);
    fs::write(migration_dir.join("up.sql"), &up_sql)?;
    fs::write(migration_dir.join("down.sql"), &down_sql)?;

    println!(
        "{} Generated model: {}",
        "✓".green().bold(),
        names.struct_name.cyan()
    );
    println!("  Created: src/models/{}.rs", names.snake);
    println!("  Created: migrations/{}/up.sql", migration_name);
    println!("  Created: migrations/{}/down.sql", migration_name);
    println!("  Next: run {}", "chopin migrate up".green());

    Ok(())
}

// ─── chopin generate scaffold ───────────────────────────────────────────────

/// Scaffold a complete, wired-up CRUD resource — model, migration, services,
/// handlers, and errors.
///
/// Usage: `chopin generate scaffold Post title:String body:String published:bool`
///
/// Generated layout:
/// ```text
/// src/apps/post/
///   mod.rs        — module declarations
///   models.rs     — Post + CreatePost + UpdatePost structs
///   services.rs   — list / get / create / update / delete via chopin_pg::pool()
///   errors.rs     — PostError with #[derive(IntoResponse)]
///   handlers.rs   — 5 REST handlers wired to services
/// migrations/<ts>_create_posts/
///   up.sql / down.sql
/// ```
pub fn generate_scaffold(project_dir: &Path, name: &str, field_defs: &[String]) -> Result<()> {
    let names = model_names(name)?;
    let fields = parse_fields(field_defs)?;
    let ModelNames {
        struct_name,
        snake: snake_name,
        table: table_name,
    } = &names;
    let route_base = format!("/{table_name}");

    let app_dir = project_dir.join("src/apps").join(snake_name);
    if app_dir.exists() {
        bail!(
            "App '{}' already exists at {}",
            snake_name,
            app_dir.display()
        );
    }

    ensure_dependencies(
        project_dir,
        &[
            chopin_dep("chopin-core"),
            chopin_dep("chopin-macros"),
            chopin_dep("chopin-orm"),
            chopin_dep("chopin-pg"),
        ]
        .into_iter()
        .chain(serde_deps())
        .collect::<Vec<_>>(),
    )?;
    fs::create_dir_all(&app_dir)?;

    // ── mod.rs ──────────────────────────────────────────────────────────
    fs::write(
        app_dir.join("mod.rs"),
        "pub mod errors;\npub mod handlers;\npub mod models;\npub mod services;\n",
    )?;

    // ── models.rs ───────────────────────────────────────────────────────
    let create_decls: String = fields
        .iter()
        .map(|f| {
            // Booleans default to false in the database, so they are optional
            // in the request body too.
            let default = if f.inner_ty == "bool" && !f.optional {
                "    #[serde(default)]\n"
            } else {
                ""
            };
            format!("{default}    pub {}: {},\n", f.name, f.rust_ty())
        })
        .collect();
    let update_decls: String = fields
        .iter()
        .map(|f| format!("    pub {}: Option<{}>,\n", f.name, f.inner_ty))
        .collect();
    let models_rs = format!(
        r#"use chopin_orm::Model;
use serde::{{Deserialize, Serialize}};

{model}
/// Request body for `POST {route_base}`.
#[derive(Debug, Deserialize)]
pub struct Create{struct_name} {{
{create_decls}}}

/// Request body for `PUT {route_base}/:id` — omitted fields are left unchanged.
#[derive(Debug, Deserialize)]
pub struct Update{struct_name} {{
{update_decls}}}
"#,
        model = model_struct(&names, &fields),
    );
    fs::write(app_dir.join("models.rs"), &models_rs)?;

    // ── errors.rs ───────────────────────────────────────────────────────
    let errors_rs = format!(
        r#"use chopin_macros::IntoResponse;

/// Domain errors for {table_name}. `#[derive(IntoResponse)]` maps each variant
/// to its HTTP status.
#[derive(Debug, IntoResponse)]
pub enum {struct_name}Error {{
    #[status(404)]
    NotFound(i32),
    #[status(422)]
    Validation(String),
    #[status(500)]
    Db(chopin_orm::OrmError),
}}

impl std::fmt::Display for {struct_name}Error {{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {{
        match self {{
            Self::NotFound(id) => write!(f, "{snake_name} {{id}} not found"),
            Self::Validation(msg) => write!(f, "validation failed: {{msg}}"),
            Self::Db(e) => write!(f, "database error: {{e}}"),
        }}
    }}
}}

impl std::error::Error for {struct_name}Error {{}}

impl From<chopin_orm::OrmError> for {struct_name}Error {{
    fn from(e: chopin_orm::OrmError) -> Self {{
        match e {{
            chopin_orm::OrmError::Validation(errors) => Self::Validation(errors.join(", ")),
            other => Self::Db(other),
        }}
    }}
}}
"#
    );
    fs::write(app_dir.join("errors.rs"), &errors_rs)?;

    // ── services.rs ─────────────────────────────────────────────────────
    let create_struct_fields: String = fields
        .iter()
        .map(|f| format!("        {n}: body.{n},\n", n = f.name))
        .collect();
    let update_fields: String = fields
        .iter()
        .map(|f| {
            let value = if f.optional { "Some(v)" } else { "v" };
            format!(
                "    if let Some(v) = body.{n} {{\n        item.{n} = {value};\n    }}\n",
                n = f.name
            )
        })
        .collect();
    let services_rs = format!(
        r#"use chopin_orm::{{Executor, Model, ToSql}};

use super::errors::{struct_name}Error;
use super::models::{{Create{struct_name}, {struct_name}, Update{struct_name}}};

/// All {table_name}, ordered by id.
pub fn list() -> Result<Vec<{struct_name}>, {struct_name}Error> {{
    Ok({struct_name}::find().order_by("id").all(chopin_pg::pool())?)
}}

/// One {snake_name} by id.
pub fn get(id: i32) -> Result<{struct_name}, {struct_name}Error> {{
    {struct_name}::find()
        .filter(("id = {{}}", vec![id.to_sql()]))
        .one(chopin_pg::pool())?
        .ok_or({struct_name}Error::NotFound(id))
}}

/// Insert a new {snake_name}; the generated id is filled in.
pub fn create(body: Create{struct_name}) -> Result<{struct_name}, {struct_name}Error> {{
    let mut item = {struct_name} {{
        id: 0,
{create_struct_fields}    }};
    item.insert(chopin_pg::pool())?;
    Ok(item)
}}

/// Apply the fields present in `body` to an existing {snake_name}.
pub fn update(id: i32, body: Update{struct_name}) -> Result<{struct_name}, {struct_name}Error> {{
    let mut item = get(id)?;
{update_fields}    item.update(chopin_pg::pool())?;
    Ok(item)
}}

/// Delete a {snake_name}.
pub fn delete(id: i32) -> Result<(), {struct_name}Error> {{
    let deleted = Executor::execute(
        chopin_pg::pool(),
        "DELETE FROM {table_name} WHERE id = $1",
        &[&id],
    )?;
    if deleted == 0 {{
        return Err({struct_name}Error::NotFound(id));
    }}
    Ok(())
}}
"#
    );
    fs::write(app_dir.join("services.rs"), &services_rs)?;

    // ── handlers.rs ─────────────────────────────────────────────────────
    let helpers = handler_helpers(
        &format!("{struct_name}Error"),
        table_name,
        &format!("{struct_name}Error::Db(_)"),
    );
    let handlers_rs = format!(
        r#"{HANDLERS_ALLOW}
use chopin_core::{{Context, Response}};
use chopin_macros::{{delete, get, post, put}};
use serde::Serialize;

use super::errors::{struct_name}Error;
use super::services;

{helpers}
/// List {table_name}.
#[get("{route_base}")]
pub fn index(_ctx: Context) -> Result<Response, Response> {{
    let items = services::list().map_err(fail)?;
    Ok(json(200, &items))
}}

/// Show one {snake_name}.
#[get("{route_base}/:id")]
pub fn show(ctx: Context) -> Result<Response, Response> {{
    let id: i32 = ctx.param_parse("id")?;
    let item = services::get(id).map_err(fail)?;
    Ok(json(200, &item))
}}

/// Create a {snake_name} from a JSON body.
#[post("{route_base}")]
pub fn create(ctx: Context) -> Result<Response, Response> {{
    let item = services::create(ctx.body_json()?).map_err(fail)?;
    Ok(json(201, &item))
}}

/// Update a {snake_name} from a JSON body (omitted fields are unchanged).
#[put("{route_base}/:id")]
pub fn update(ctx: Context) -> Result<Response, Response> {{
    let id: i32 = ctx.param_parse("id")?;
    let item = services::update(id, ctx.body_json()?).map_err(fail)?;
    Ok(json(200, &item))
}}

/// Delete a {snake_name}.
#[delete("{route_base}/:id")]
pub fn destroy(ctx: Context) -> Result<Response, Response> {{
    let id: i32 = ctx.param_parse("id")?;
    services::delete(id).map_err(fail)?;
    Ok(Response::new(204))
}}
"#
    );
    fs::write(app_dir.join("handlers.rs"), &handlers_rs)?;

    // ── migration ───────────────────────────────────────────────────────
    let (migration_name, migration_dir) =
        crate::migrations::create_migration_dir(project_dir, &format!("create_{table_name}"))?;
    let (up_sql, down_sql) = table_sql(table_name, &fields);
    fs::write(migration_dir.join("up.sql"), &up_sql)?;
    fs::write(migration_dir.join("down.sql"), &down_sql)?;

    register_module(&project_dir.join("src/apps/mod.rs"), snake_name)?;

    // ── summary ─────────────────────────────────────────────────────────
    println!(
        "{} Scaffold generated: {}",
        "✓".green().bold(),
        struct_name.cyan()
    );
    println!("  src/apps/{}/", snake_name);
    println!("    ├── mod.rs");
    println!("    ├── models.rs      ({struct_name}, Create{struct_name}, Update{struct_name})");
    println!("    ├── services.rs    (list / get / create / update / delete)");
    println!("    ├── errors.rs      ({struct_name}Error with #[derive(IntoResponse)])");
    println!("    └── handlers.rs    (GET/POST/PUT/DELETE {route_base})");
    println!("  migrations/{migration_name}/up.sql, down.sql");
    println!("  Registered: pub mod {snake_name}; in src/apps/mod.rs");
    println!();
    println!("  Next: run {}", "chopin migrate up".green());

    Ok(())
}

// ─── chopin generate auth ───────────────────────────────────────────────────

const AUTH_MODELS_RS: &str = r#"//! Data types for the auth module: users, request/response bodies and JWT claims.
use serde::{Deserialize, Serialize};

/// Role for role-based access control.
///
/// Use with `#[require_role(AccessClaims, Role::Admin)]` (place it above the
/// route attribute) to restrict a handler to admins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Admin,
    User,
}

impl chopin_auth::Role for Role {}

impl Role {
    /// Parse the value stored in `users.role`.
    pub fn from_db(value: &str) -> Option<Self> {
        match value {
            "admin" => Some(Self::Admin),
            "user" => Some(Self::User),
            _ => None,
        }
    }
}

/// A row of the `users` table, as returned to clients (no password hash).
#[derive(Debug, Clone, Serialize)]
pub struct User {
    pub id: i64,
    pub email: String,
    pub role: Role,
    pub created_at: String,
}

/// Body of `POST /auth/register`.
#[derive(Debug, Deserialize)]
pub struct RegisterRequest {
    pub email: String,
    pub password: String,
}

/// Body of `POST /auth/login`.
#[derive(Debug, Deserialize)]
pub struct LoginRequest {
    pub email: String,
    pub password: String,
}

/// Body of `POST /auth/refresh`.
#[derive(Debug, Deserialize)]
pub struct RefreshRequest {
    pub refresh_token: String,
}

/// Optional body of `POST /auth/logout`: also revoke this refresh token.
#[derive(Debug, Default, Deserialize)]
pub struct LogoutRequest {
    pub refresh_token: Option<String>,
}

/// Returned by login and refresh.
#[derive(Debug, Serialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub refresh_token: String,
    pub token_type: &'static str,
    /// Access token lifetime in seconds.
    pub expires_in: u64,
    /// Refresh token lifetime in seconds.
    pub refresh_expires_in: u64,
}

// ── JWT claims ───────────────────────────────────────────────────────────────

/// `typ` claim of access tokens. Deserializing any other value fails, so a
/// refresh token can never be decoded as [`AccessClaims`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Access {
    #[serde(rename = "access")]
    Access,
}

/// `typ` claim of refresh tokens. Deserializing any other value fails, so an
/// access token can never be decoded as [`RefreshClaims`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refresh {
    #[serde(rename = "refresh")]
    Refresh,
}

/// JWT claims; `T` is the token type marker ([`Access`] or [`Refresh`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Claims<T> {
    /// User id.
    pub sub: String,
    /// Unique token id, used for revocation.
    pub jti: String,
    pub iat: u64,
    pub exp: u64,
    pub role: Role,
    pub typ: T,
}

/// Claims of an access token — use with `Auth<AccessClaims>` and
/// `#[require_role(AccessClaims, Role::Admin)]`.
pub type AccessClaims = Claims<Access>;
/// Claims of a refresh token — accepted only by `POST /auth/refresh` and
/// `POST /auth/logout`.
pub type RefreshClaims = Claims<Refresh>;

impl<T> chopin_auth::HasJti for Claims<T> {
    fn jti(&self) -> Option<&str> {
        Some(&self.jti)
    }

    fn exp(&self) -> Option<u64> {
        Some(self.exp)
    }
}

impl chopin_auth::RoleCheck<Role> for AccessClaims {
    fn has_role(&self, role: &Role) -> bool {
        self.role == *role
    }
}
"#;

const AUTH_ERRORS_RS: &str = r#"//! Domain errors for the auth module.
use chopin_macros::IntoResponse;

/// Auth failures. `#[derive(IntoResponse)]` maps each variant to its status.
#[derive(Debug, IntoResponse)]
pub enum AuthError {
    /// The email address is already registered.
    #[status(409)]
    EmailTaken,
    /// Well-formed request with invalid content (bad email, short password).
    #[status(422)]
    Invalid(String),
    /// Unknown email or wrong password (deliberately indistinguishable).
    #[status(401)]
    InvalidCredentials,
    /// Missing, malformed, expired, revoked or wrong-type token.
    #[status(401)]
    Unauthorized,
    /// Misconfiguration or crypto failure.
    #[status(500)]
    Internal(String),
    /// Database failure.
    #[status(500)]
    Database(String),
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmailTaken => f.write_str("email already registered"),
            Self::Invalid(msg) => f.write_str(msg),
            Self::InvalidCredentials => f.write_str("invalid email or password"),
            Self::Unauthorized => f.write_str("unauthorized"),
            Self::Internal(e) => write!(f, "internal error: {e}"),
            Self::Database(e) => write!(f, "database error: {e}"),
        }
    }
}

impl std::error::Error for AuthError {}

impl From<chopin_pg::PgError> for AuthError {
    fn from(e: chopin_pg::PgError) -> Self {
        Self::Database(e.to_string())
    }
}

impl From<chopin_auth::AuthError> for AuthError {
    fn from(e: chopin_auth::AuthError) -> Self {
        match e {
            chopin_auth::AuthError::InvalidToken(_)
            | chopin_auth::AuthError::Expired
            | chopin_auth::AuthError::Revoked => Self::Unauthorized,
            other => Self::Internal(other.to_string()),
        }
    }
}
"#;

const AUTH_SERVICES_RS: &str = r#"//! Registration, login, token issuance, rotation and revocation.
//!
//! Tokens are JWTs signed by the global `chopin_auth` [`JwtManager`]. Access
//! and refresh tokens carry distinct `typ` claims, and each kind fails to
//! deserialize as the other, so a refresh token is never accepted where an
//! access token is expected (and vice versa). Refreshing rotates the refresh
//! token; logout revokes the presented tokens.
//!
//! Revoked **refresh** tokens are recorded in the `revoked_tokens` table, so
//! the revocation survives restarts and holds on every instance. Redeeming
//! one is a single `INSERT … ON CONFLICT DO NOTHING`: it succeeds for exactly
//! one request, even when two instances receive the same token at once.
//!
//! Revoked **access** tokens are kept in an in-memory [`TokenBlacklist`],
//! because they are checked on every authenticated request. Such a
//! revocation is lost on restart and not seen by other instances, so a
//! logged-out access token stays usable there until it expires (at most
//! [`ACCESS_TTL`]).
use std::sync::OnceLock;
use std::time::Duration;

use chopin_auth::extractor::GLOBAL_JWT_MANAGER;
use chopin_auth::{JwtManager, PasswordHasher, StandardClaims, TokenBlacklist};

use super::errors::AuthError;
use super::models::{
    Access, AccessClaims, Claims, LoginRequest, LogoutRequest, Refresh, RefreshClaims,
    RefreshRequest, RegisterRequest, Role, TokenResponse, User,
};

/// Access token lifetime: 15 minutes.
pub const ACCESS_TTL: u64 = 15 * 60;
/// Refresh token lifetime: 7 days.
pub const REFRESH_TTL: u64 = 7 * 24 * 60 * 60;
/// Keep revocations past `exp`: `JwtManager` accepts tokens up to 60 s after
/// expiry (clock-skew leeway).
const REVOCATION_GRACE: u64 = 120;
/// Minimum password length accepted by [`register`].
const MIN_PASSWORD_LEN: usize = 8;

static BLACKLIST: OnceLock<TokenBlacklist> = OnceLock::new();

/// Install the JWT manager and the revocation list. Call once in `main()`
/// before `serve()`:
///
/// ```rust,ignore
/// let secret = std::env::var("JWT_SECRET").expect("JWT_SECRET must be set");
/// apps::auth::services::init(secret.as_bytes());
/// ```
///
/// # Panics
/// If called twice, or if `secret` is shorter than 32 bytes.
pub fn init(secret: &[u8]) {
    assert!(secret.len() >= 32, "JWT secret must be at least 32 bytes");
    let blacklist = TokenBlacklist::new();
    blacklist.start_cleanup_task(Duration::from_secs(300));
    if BLACKLIST.set(blacklist.clone()).is_err() {
        panic!("apps::auth::services::init called more than once");
    }
    chopin_auth::init_jwt_manager(JwtManager::new(secret).with_blacklist(blacklist));
}

fn not_initialised() -> AuthError {
    AuthError::Internal("auth not initialised: call apps::auth::services::init() in main".into())
}

fn jwt() -> Result<&'static JwtManager, AuthError> {
    GLOBAL_JWT_MANAGER.get().ok_or_else(not_initialised)
}

/// Record a refresh token's `jti` in `revoked_tokens`. Returns `false` if it
/// was already there (the token was redeemed or revoked before).
fn revoke_persistent(jti: &str, exp: u64) -> Result<bool, AuthError> {
    let expires_at = i64::try_from(exp.saturating_add(REVOCATION_GRACE))
        .map_err(|_| AuthError::Unauthorized)?;
    let mut conn = chopin_pg::pool().get()?;
    // Entries of tokens that can no longer be presented are not needed.
    conn.execute("DELETE FROM revoked_tokens WHERE expires_at < NOW()", &[])?;
    let inserted = conn.execute(
        "INSERT INTO revoked_tokens (jti, expires_at) VALUES ($1, to_timestamp($2)) \
         ON CONFLICT (jti) DO NOTHING",
        &[&jti, &expires_at],
    )?;
    Ok(inserted == 1)
}

/// Revoke an access token on this instance (see the module docs).
fn revoke(jti: &str, exp: u64) -> Result<(), AuthError> {
    let blacklist = BLACKLIST.get().ok_or_else(not_initialised)?;
    blacklist.revoke(jti.to_string(), Some(exp.saturating_add(REVOCATION_GRACE)));
    Ok(())
}

fn parse_role(value: &str) -> Result<Role, AuthError> {
    Role::from_db(value)
        .ok_or_else(|| AuthError::Internal(format!("unknown role '{value}' in users table")))
}

fn normalize_email(raw: &str) -> Result<String, AuthError> {
    let email = raw.trim().to_lowercase();
    let valid = email.len() <= 254
        && !email.contains(char::is_whitespace)
        && email.split_once('@').is_some_and(|(local, domain)| {
            !local.is_empty()
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
                && !domain.contains('@')
        });
    if valid {
        Ok(email)
    } else {
        Err(AuthError::Invalid("invalid email address".into()))
    }
}

/// A valid Argon2 hash used to spend the same time on unknown emails as on
/// wrong passwords, so login timing does not reveal registered addresses.
fn dummy_hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| {
        PasswordHasher::interactive()
            .hash(b"chopin-timing-equalizer")
            .unwrap_or_default()
    })
}

/// Register a new user with the `user` role.
pub fn register(req: RegisterRequest) -> Result<User, AuthError> {
    let email = normalize_email(&req.email)?;
    if req.password.chars().count() < MIN_PASSWORD_LEN {
        return Err(AuthError::Invalid(format!(
            "password must be at least {MIN_PASSWORD_LEN} characters"
        )));
    }
    let hash = PasswordHasher::interactive()
        .hash(req.password.as_bytes())
        .map_err(|e| AuthError::Internal(e.to_string()))?;

    let row = {
        let mut conn = chopin_pg::pool().get()?;
        conn.query_opt(
            "INSERT INTO users (email, password_hash) VALUES ($1, $2) \
             ON CONFLICT (email) DO NOTHING \
             RETURNING id, role, created_at::text",
            &[&email, &hash],
        )?
    };
    let row = row.ok_or(AuthError::EmailTaken)?;
    Ok(User {
        id: row.get_typed(0)?,
        email,
        role: parse_role(&row.get_typed::<String>(1)?)?,
        created_at: row.get_typed(2)?,
    })
}

/// Verify credentials and issue an access/refresh token pair.
pub fn login(req: LoginRequest) -> Result<TokenResponse, AuthError> {
    let email = req.email.trim().to_lowercase();
    let row = {
        let mut conn = chopin_pg::pool().get()?;
        conn.query_opt(
            "SELECT id, password_hash, role FROM users WHERE email = $1",
            &[&email],
        )?
    };
    let Some(row) = row else {
        let _ = chopin_auth::verify_password(req.password.as_bytes(), dummy_hash());
        return Err(AuthError::InvalidCredentials);
    };
    let user_id: i64 = row.get_typed(0)?;
    let hash: String = row.get_typed(1)?;
    let role = parse_role(&row.get_typed::<String>(2)?)?;
    let valid = chopin_auth::verify_password(req.password.as_bytes(), &hash)
        .map_err(|e| AuthError::Internal(e.to_string()))?;
    if !valid {
        return Err(AuthError::InvalidCredentials);
    }
    issue_tokens(user_id, role)
}

fn new_claims<T>(user_id: i64, role: Role, ttl: u64, typ: T) -> Claims<T> {
    // StandardClaims generates a fresh `jti` and the `iat` / `exp` timestamps.
    let base = StandardClaims::<()>::new(user_id.to_string(), ttl, None, None);
    Claims {
        sub: base.sub,
        jti: base.jti,
        iat: base.iat,
        exp: base.exp,
        role,
        typ,
    }
}

/// Sign a new access token and a new refresh token for `user_id`.
pub fn issue_tokens(user_id: i64, role: Role) -> Result<TokenResponse, AuthError> {
    let jwt = jwt()?;
    let access: AccessClaims = new_claims(user_id, role, ACCESS_TTL, Access::Access);
    let refresh: RefreshClaims = new_claims(user_id, role, REFRESH_TTL, Refresh::Refresh);
    Ok(TokenResponse {
        access_token: jwt.encode(&access)?,
        refresh_token: jwt.encode_refresh(&refresh)?,
        token_type: "Bearer",
        expires_in: ACCESS_TTL,
        refresh_expires_in: REFRESH_TTL,
    })
}

/// Exchange a refresh token for a new token pair. The presented refresh token
/// is revoked (rotation), so a stolen token cannot be extended indefinitely
/// alongside the legitimate client.
pub fn refresh(req: RefreshRequest) -> Result<TokenResponse, AuthError> {
    // Rejects access tokens (wrong `typ`), expired and tampered tokens.
    let old: RefreshClaims = jwt()?.decode_refresh(&req.refresh_token)?;
    // Redeem it: the INSERT succeeds for exactly one request, on any
    // instance, so a replayed or logged-out token is refused.
    if !revoke_persistent(&old.jti, old.exp)? {
        return Err(AuthError::Unauthorized);
    }

    // Re-read the user: deleted users cannot refresh, role changes apply.
    let user_id: i64 = old.sub.parse().map_err(|_| AuthError::Unauthorized)?;
    let row = {
        let mut conn = chopin_pg::pool().get()?;
        conn.query_opt("SELECT role FROM users WHERE id = $1", &[&user_id])?
    };
    let row = row.ok_or(AuthError::Unauthorized)?;
    issue_tokens(user_id, parse_role(&row.get_typed::<String>(0)?)?)
}

/// Revoke the access token and, if given, the matching refresh token.
pub fn logout(access_token: &str, req: LogoutRequest) -> Result<(), AuthError> {
    let jwt = jwt()?;
    let access: AccessClaims = jwt.decode(access_token)?;
    let refresh = match req.refresh_token.as_deref() {
        Some(token) => {
            let refresh: RefreshClaims = jwt.decode_refresh(token)?;
            if refresh.sub != access.sub {
                return Err(AuthError::Unauthorized);
            }
            Some(refresh)
        }
        None => None,
    };
    revoke(&access.jti, access.exp)?;
    if let Some(refresh) = refresh {
        revoke_persistent(&refresh.jti, refresh.exp)?;
    }
    Ok(())
}
"#;

const AUTH_HANDLERS_RS_HEAD: &str = r#"//! HTTP handlers for the auth module, mounted by
//! `Chopin::new().mount_all_routes()`.
//!
//! | Route | Input | Result |
//! |---|---|---|
//! | `POST /auth/register` | `{"email", "password"}` | `201` + user |
//! | `POST /auth/login` | `{"email", "password"}` | `200` + access & refresh token |
//! | `POST /auth/refresh` | `{"refresh_token"}` | `200` + new pair; old refresh token revoked |
//! | `POST /auth/logout` | `Authorization: Bearer <access>`, optional `{"refresh_token"}` | `204`; tokens revoked |
//! | `GET /auth/me` | `Authorization: Bearer <access>` | `200` + `{"id", "role"}` |
// Handlers return `Result<Response, Response>` so `?` can short-circuit with
// an error response; the large `Err` type is intended.
#![allow(clippy::result_large_err)]

use chopin_auth::Auth;
use chopin_core::{Context, Response};
use chopin_macros::{get, post};
use serde::Serialize;

use super::errors::AuthError;
use super::models::AccessClaims;
use super::services;

"#;

const AUTH_HANDLERS_RS_TAIL: &str = r#"
/// The bearer token from the `Authorization` header.
fn bearer_token<'a>(ctx: &Context<'a>) -> Option<&'a str> {
    let (scheme, token) = ctx.header("authorization")?.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then(|| token.trim())
}

/// Register a new user.
#[post("/auth/register")]
pub fn register(ctx: Context) -> Result<Response, Response> {
    let user = services::register(ctx.body_json()?).map_err(fail)?;
    Ok(json(201, &user))
}

/// Exchange email and password for an access token and a refresh token.
#[post("/auth/login")]
pub fn login(ctx: Context) -> Result<Response, Response> {
    let tokens = services::login(ctx.body_json()?).map_err(fail)?;
    Ok(json(200, &tokens))
}

/// Rotate a refresh token. Access tokens are rejected with 401.
#[post("/auth/refresh")]
pub fn refresh(ctx: Context) -> Result<Response, Response> {
    let tokens = services::refresh(ctx.body_json()?).map_err(fail)?;
    Ok(json(200, &tokens))
}

/// Revoke the current access token (and the refresh token, if sent).
#[post("/auth/logout")]
pub fn logout(ctx: Context) -> Result<Response, Response> {
    let token = bearer_token(&ctx).ok_or_else(Response::unauthorized)?;
    let body = if ctx.req.body.is_empty() {
        Default::default()
    } else {
        ctx.body_json()?
    };
    services::logout(token, body).map_err(fail)?;
    Ok(Response::new(204))
}

/// The authenticated user. `Auth<AccessClaims>` answers 401 for missing,
/// expired, revoked and refresh tokens.
#[get("/auth/me")]
pub fn me(ctx: Context) -> Result<Response, Response> {
    let Auth { claims } = ctx.extract::<Auth<AccessClaims>>()?;
    Ok(json(
        200,
        &serde_json::json!({ "id": claims.sub, "role": claims.role }),
    ))
}
"#;

const AUTH_UP_SQL: &str = r#"CREATE TABLE users (
    id            BIGSERIAL    PRIMARY KEY,
    email         TEXT         NOT NULL UNIQUE,
    password_hash TEXT         NOT NULL,
    role          TEXT         NOT NULL DEFAULT 'user' CHECK (role IN ('admin', 'user')),
    created_at    TIMESTAMPTZ  NOT NULL DEFAULT NOW()
);

-- Redeemed and logged-out refresh tokens (by `jti`), until they expire.
CREATE TABLE revoked_tokens (
    jti        TEXT        PRIMARY KEY,
    expires_at TIMESTAMPTZ NOT NULL
);
CREATE INDEX revoked_tokens_expires_at ON revoked_tokens (expires_at);
"#;

const AUTH_DOWN_SQL: &str = "DROP TABLE revoked_tokens;\nDROP TABLE users;\n";

/// Scaffold a complete authentication module: user registration and login
/// against the `users` table, access/refresh JWTs, refresh-token rotation
/// and revocation on logout.
///
/// Generated layout:
/// ```text
/// src/apps/auth/
///   mod.rs        — module declarations
///   models.rs     — Role, User, request/response bodies, Access/Refresh claims
///   handlers.rs   — POST /auth/{register,login,refresh,logout}, GET /auth/me
///   services.rs   — init(), register(), login(), refresh(), logout()
///   errors.rs     — AuthError with #[derive(IntoResponse)]
/// migrations/<ts>_create_users/
///   up.sql / down.sql — `users` and `revoked_tokens` tables
/// ```
pub fn generate_auth(project_dir: &Path) -> Result<()> {
    let auth_dir = project_dir.join("src/apps/auth");
    if auth_dir.exists() {
        bail!("Auth module already exists at {}", auth_dir.display());
    }

    ensure_dependencies(
        project_dir,
        &[
            chopin_dep("chopin-auth"),
            chopin_dep("chopin-core"),
            chopin_dep("chopin-macros"),
            chopin_dep("chopin-pg"),
        ]
        .into_iter()
        .chain(serde_deps())
        .collect::<Vec<_>>(),
    )?;
    fs::create_dir_all(&auth_dir)?;

    fs::write(
        auth_dir.join("mod.rs"),
        "pub mod errors;\npub mod handlers;\npub mod models;\npub mod services;\n",
    )?;
    fs::write(auth_dir.join("models.rs"), AUTH_MODELS_RS)?;
    fs::write(auth_dir.join("errors.rs"), AUTH_ERRORS_RS)?;
    fs::write(auth_dir.join("services.rs"), AUTH_SERVICES_RS)?;
    let handlers = format!(
        "{AUTH_HANDLERS_RS_HEAD}{}{AUTH_HANDLERS_RS_TAIL}",
        handler_helpers(
            "AuthError",
            "auth",
            "AuthError::Internal(_) | AuthError::Database(_)"
        )
    );
    fs::write(auth_dir.join("handlers.rs"), handlers)?;

    let (migration_name, migration_dir) =
        crate::migrations::create_migration_dir(project_dir, "create_users")?;
    fs::write(migration_dir.join("up.sql"), AUTH_UP_SQL)?;
    fs::write(migration_dir.join("down.sql"), AUTH_DOWN_SQL)?;

    register_module(&project_dir.join("src/apps/mod.rs"), "auth")?;

    println!("{} Generated auth module", "✓".green().bold());
    println!("  Created: src/apps/auth/");
    println!("    ├── mod.rs       (module declarations)");
    println!("    ├── models.rs    (Role, User, request bodies, Access/Refresh claims)");
    println!("    ├── handlers.rs  (register, login, refresh, logout, me)");
    println!("    ├── services.rs  (init, register, login, refresh, logout)");
    println!("    └── errors.rs    (AuthError)");
    println!(
        "  Created: migrations/{}/up.sql, down.sql (users, revoked_tokens)",
        migration_name
    );
    println!("  Registered: pub mod auth; in src/apps/mod.rs");
    println!();
    println!(
        "  {} in src/main.rs, before serve() (secret: at least 32 bytes):",
        "Next:".cyan()
    );
    println!(
        "    {}",
        "apps::auth::services::init(std::env::var(\"JWT_SECRET\").expect(\"JWT_SECRET\").as_bytes());"
            .yellow()
    );
    println!("  Then run {}", "chopin migrate up".green());

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(path: impl AsRef<Path>) -> String {
        fs::read_to_string(path).unwrap()
    }

    fn migration_dirs(project: &Path) -> Vec<std::path::PathBuf> {
        let mut dirs: Vec<_> = fs::read_dir(project.join("migrations"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        dirs.sort();
        dirs
    }

    // ── names ────────────────────────────────────────────────────────────

    #[test]
    fn test_to_pascal_case() {
        assert_eq!(to_pascal_case("todo"), "Todo");
        assert_eq!(to_pascal_case("user_profile"), "UserProfile");
        assert_eq!(to_pascal_case("billing"), "Billing");
        assert_eq!(to_pascal_case(""), "");
        assert_eq!(to_pascal_case("a"), "A");
        assert_eq!(to_pascal_case("order_line_item"), "OrderLineItem");
        assert_eq!(to_pascal_case("a_b_c_d"), "ABCD");
        assert_eq!(to_pascal_case("user_"), "User");
        assert_eq!(to_pascal_case("order_123"), "Order123");
        assert_eq!(to_pascal_case("v2_api"), "V2Api");
    }

    #[test]
    fn test_to_snake_case() {
        assert_eq!(to_snake_case("Post"), "post");
        assert_eq!(to_snake_case("BlogPost"), "blog_post");
        assert_eq!(to_snake_case("HTTPServer"), "http_server");
        assert_eq!(to_snake_case("V2Api"), "v2_api");
    }

    #[test]
    fn test_model_names() {
        let n = model_names("blog_post").unwrap();
        assert_eq!(
            (n.struct_name.as_str(), n.snake.as_str(), n.table.as_str()),
            ("BlogPost", "blog_post", "blog_posts")
        );
        for bad in [
            "",
            "../Evil",
            "a/b",
            "Foo-Bar",
            "1Post",
            "Self",
            "Type",
            "has space",
        ] {
            assert!(model_names(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn test_module_names() {
        assert!(validate_module_name("app", "todo_items").is_ok());
        for bad in ["", "Todos", "../x", "a/b", "a.b", "mod", "type", "_x", "1x"] {
            assert!(
                validate_module_name("app", bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn test_parse_fields() {
        let fields = parse_fields(&[
            "title:string".into(),
            "views:i64".into(),
            "rating:f32?".into(),
            "published:bool".into(),
        ])
        .unwrap();
        assert_eq!(fields[0].rust_ty(), "String");
        assert_eq!(fields[0].sql_ty, "TEXT NOT NULL");
        assert_eq!(fields[1].sql_ty, "BIGINT NOT NULL");
        assert_eq!(fields[2].rust_ty(), "Option<f32>");
        assert_eq!(fields[2].sql_ty, "REAL");
        assert_eq!(fields[3].sql_ty, "BOOLEAN NOT NULL DEFAULT false");
    }

    #[test]
    fn test_parse_fields_rejects_bad_input() {
        for bad in [
            "noколон",
            "Title:string",
            "../x:string",
            "a-b:string",
            "type:string",
            "order:string",
            "id:i32",
            "name:varchar",
            "_:string",
        ] {
            assert!(
                parse_fields(&[bad.to_string()]).is_err(),
                "{bad:?} should be rejected"
            );
        }
        assert!(parse_fields(&["a:string".into(), "a:i32".into()]).is_err());
        assert!(parse_fields(&[]).is_err());
    }

    // ── chopin new ───────────────────────────────────────────────────────

    #[test]
    fn test_create_project_uses_cli_version() {
        let dir = tempfile::tempdir().unwrap();
        create_project(dir.path(), "demo").unwrap();
        let cargo = read(dir.path().join("demo/Cargo.toml"));
        let parsed: toml::Table = cargo.parse().unwrap();
        let deps = parsed["dependencies"].as_table().unwrap();
        for krate in ["chopin-core", "chopin-macros", "chopin-orm", "chopin-pg"] {
            assert_eq!(
                deps[krate].as_str(),
                Some(CHOPIN_VERSION),
                "{krate} should match the CLI version"
            );
        }
        assert!(dir.path().join("demo/src/apps/mod.rs").exists());
    }

    #[test]
    fn test_create_project_rejects_bad_names() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["../escape", "a/b", "", "1abc", "fn"] {
            assert!(
                create_project(dir.path(), bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    // ── chopin generate app ──────────────────────────────────────────────

    #[test]
    fn test_generate_app_creates_files_and_registers_module() {
        let dir = tempfile::tempdir().unwrap();
        generate_app(dir.path(), "widget").unwrap();
        let app_dir = dir.path().join("src/apps/widget");
        for file in [
            "mod.rs",
            "models.rs",
            "services.rs",
            "errors.rs",
            "handlers.rs",
            "tests.rs",
        ] {
            assert!(app_dir.join(file).exists(), "{file} missing");
        }
        assert!(read(app_dir.join("mod.rs")).contains("mod tests;"));
        let apps_mod = read(dir.path().join("src/apps/mod.rs"));
        assert!(apps_mod.contains("pub mod widget;"), "{apps_mod}");
    }

    #[test]
    fn test_generate_app_model_contains_pascal_name() {
        let dir = tempfile::tempdir().unwrap();
        generate_app(dir.path(), "order_item").unwrap();
        let models = read(dir.path().join("src/apps/order_item/models.rs"));
        assert!(models.contains("pub struct OrderItem"));
    }

    #[test]
    fn test_generate_app_duplicate_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        generate_app(dir.path(), "product").unwrap();
        assert!(generate_app(dir.path(), "product").is_err());
        assert_eq!(
            read(dir.path().join("src/apps/mod.rs"))
                .matches("pub mod product;")
                .count(),
            1
        );
    }

    #[test]
    fn test_generate_app_adds_missing_dependencies() {
        let dir = tempfile::tempdir().unwrap();
        create_project(dir.path(), "demo").unwrap();
        let project = dir.path().join("demo");
        // A project created by an older CLI without some dependencies.
        fs::write(
            project.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
             [dependencies]\nchopin-core = \"0.5\"\n\n[profile.release]\nlto = true\n",
        )
        .unwrap();
        generate_app(&project, "things").unwrap();
        let parsed: toml::Table = read(project.join("Cargo.toml")).parse().unwrap();
        let deps = parsed["dependencies"].as_table().unwrap();
        assert_eq!(deps["chopin-core"].as_str(), Some("0.5"), "kept as is");
        assert_eq!(deps["chopin-macros"].as_str(), Some(CHOPIN_VERSION));
        assert_eq!(deps["chopin-pg"].as_str(), Some(CHOPIN_VERSION));
        assert!(deps.contains_key("serde") && deps.contains_key("serde_json"));
        assert!(parsed["profile"]["release"]["lto"].as_bool().unwrap());
    }

    // ── chopin generate handler ──────────────────────────────────────────

    #[test]
    fn test_generate_handler_appends_and_rejects_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        generate_auth(dir.path()).unwrap();
        generate_handler(dir.path(), "auth", "ping").unwrap();
        let handlers = read(dir.path().join("src/apps/auth/handlers.rs"));
        assert!(handlers.contains("#[chopin_core::get(\"/auth/ping\")]"));
        assert!(generate_handler(dir.path(), "auth", "ping").is_err());
        assert!(generate_handler(dir.path(), "auth", "../x").is_err());
        assert!(generate_handler(dir.path(), "../auth", "x").is_err());
    }

    // ── chopin generate model ────────────────────────────────────────────

    #[test]
    fn test_generate_model_writes_model_and_migration() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/main.rs"),
            "use chopin_core::Chopin;\nmod apps;\n\nfn main() {}\n",
        )
        .unwrap();
        generate_model(
            dir.path(),
            "BlogPost",
            &["title:string".into(), "score:f64?".into()],
            false,
        )
        .unwrap();

        let model = read(dir.path().join("src/models/blog_post.rs"));
        assert!(model.contains("#[model(table_name = \"blog_posts\")]"));
        assert!(model.contains("pub score: Option<f64>,"));
        assert!(model.contains("impl chopin_orm::Validate for BlogPost {}"));
        assert!(read(dir.path().join("src/models/mod.rs")).contains("pub mod blog_post;"));
        let main = read(dir.path().join("src/main.rs"));
        assert!(main.contains("mod apps;\nmod models;\n"), "{main}");

        let migrations = migration_dirs(dir.path());
        assert_eq!(migrations.len(), 1);
        assert!(
            migrations[0]
                .to_string_lossy()
                .ends_with("_create_blog_posts")
        );
        let up = read(migrations[0].join("up.sql"));
        assert!(up.contains("CREATE TABLE blog_posts"));
        assert!(up.contains("score DOUBLE PRECISION\n"));
        assert_eq!(
            read(migrations[0].join("down.sql")),
            "DROP TABLE blog_posts;\n"
        );
    }

    #[test]
    fn test_generate_model_refuses_to_overwrite_without_force() {
        let dir = tempfile::tempdir().unwrap();
        generate_model(dir.path(), "User", &["name:string".into()], false).unwrap();
        let path = dir.path().join("src/models/user.rs");
        fs::write(&path, "// hand-edited\n").unwrap();

        let err = generate_model(dir.path(), "User", &["name:string".into()], false).unwrap_err();
        assert!(err.to_string().contains("--force"), "{err}");
        assert_eq!(read(&path), "// hand-edited\n");
        assert_eq!(migration_dirs(dir.path()).len(), 1, "no new migration");

        generate_model(dir.path(), "User", &["name:string".into()], true).unwrap();
        assert!(read(&path).contains("pub struct User"));
        assert_eq!(
            read(dir.path().join("src/models/mod.rs")),
            "pub mod user;\n"
        );
    }

    #[test]
    fn test_generate_model_rejects_invalid_names_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        assert!(generate_model(dir.path(), "../Evil", &["a:string".into()], false).is_err());
        assert!(generate_model(dir.path(), "Post", &["../a:string".into()], false).is_err());
        assert!(!dir.path().join("src").exists());
        assert!(!dir.path().join("migrations").exists());
    }

    // ── chopin generate scaffold ─────────────────────────────────────────

    #[test]
    fn test_generate_scaffold_uses_real_orm_api() {
        let dir = tempfile::tempdir().unwrap();
        generate_scaffold(
            dir.path(),
            "Post",
            &[
                "title:string".into(),
                "published:bool".into(),
                "rating:f32?".into(),
            ],
        )
        .unwrap();
        let app = dir.path().join("src/apps/post");
        let services = read(app.join("services.rs"));
        for missing_api in ["find_all", "find_by_id", "delete_by_id", ".set("] {
            assert!(
                !services.contains(missing_api),
                "{missing_api} does not exist"
            );
        }
        assert!(services.contains("Post::find()"));
        assert!(services.contains("item.insert(chopin_pg::pool())?"));
        assert!(services.contains("item.rating = Some(v);"));
        assert!(read(app.join("models.rs")).contains("impl chopin_orm::Validate for Post {}"));
        assert!(read(dir.path().join("src/apps/mod.rs")).contains("pub mod post;"));
        let migrations = migration_dirs(dir.path());
        assert!(migrations[0].to_string_lossy().ends_with("_create_posts"));
    }

    // ── chopin generate auth ─────────────────────────────────────────────

    #[test]
    fn test_generate_auth_creates_all_files() {
        let dir = tempfile::tempdir().unwrap();
        generate_auth(dir.path()).unwrap();
        let auth_dir = dir.path().join("src/apps/auth");
        for file in [
            "mod.rs",
            "models.rs",
            "handlers.rs",
            "services.rs",
            "errors.rs",
        ] {
            assert!(auth_dir.join(file).exists(), "{file} missing");
        }
        assert!(read(dir.path().join("src/apps/mod.rs")).contains("pub mod auth;"));
    }

    #[test]
    fn test_generate_auth_migration() {
        let dir = tempfile::tempdir().unwrap();
        generate_auth(dir.path()).unwrap();
        let migrations = migration_dirs(dir.path());
        assert_eq!(migrations.len(), 1, "expected exactly one migration");
        let up = read(migrations[0].join("up.sql"));
        assert!(up.contains("CREATE TABLE users"));
        assert!(up.contains("email"));
        assert!(up.contains("password_hash"));
        assert!(up.contains("role"));
        assert_eq!(
            read(migrations[0].join("down.sql")),
            "DROP TABLE revoked_tokens;\nDROP TABLE users;\n"
        );
    }

    #[test]
    fn test_generate_auth_token_types_and_revocation() {
        let dir = tempfile::tempdir().unwrap();
        generate_auth(dir.path()).unwrap();
        let auth = dir.path().join("src/apps/auth");
        let models = read(auth.join("models.rs"));
        assert!(models.contains("enum Role"));
        assert!(models.contains("pub type AccessClaims = Claims<Access>;"));
        assert!(models.contains("pub type RefreshClaims = Claims<Refresh>;"));

        let services = read(auth.join("services.rs"));
        // Refresh only accepts refresh tokens and redeems the old one in the
        // database (atomic across instances, kept across restarts).
        assert!(
            services
                .contains("let old: RefreshClaims = jwt()?.decode_refresh(&req.refresh_token)?;")
        );
        assert!(services.contains("if !revoke_persistent(&old.jti, old.exp)? {"));
        assert!(services.contains("ON CONFLICT (jti) DO NOTHING"));
        // Logout decodes with the claims type tokens are issued with and fails loudly.
        assert!(services.contains("let access: AccessClaims = jwt.decode(access_token)?;"));
        assert!(!services.contains("StandardClaims<()>>"));
        for missing_api in ["blacklist()", "connection::Execute", "Response::json(409"] {
            assert!(!services.contains(missing_api), "{missing_api}");
        }

        let handlers = read(auth.join("handlers.rs"));
        for route in [
            "/auth/register",
            "/auth/login",
            "/auth/logout",
            "/auth/refresh",
            "/auth/me",
        ] {
            assert!(handlers.contains(route), "{route} missing");
        }
        assert!(
            !handlers.contains("if let Ok"),
            "errors must not be ignored"
        );
    }

    #[test]
    fn test_generate_auth_duplicate_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        generate_auth(dir.path()).unwrap();
        assert!(generate_auth(dir.path()).is_err());
    }

    #[test]
    fn test_generated_migrations_apply_in_generation_order() {
        let dir = tempfile::tempdir().unwrap();
        generate_model(dir.path(), "Zebra", &["name:string".into()], false).unwrap();
        generate_auth(dir.path()).unwrap();
        generate_scaffold(dir.path(), "Apple", &["name:string".into()]).unwrap();
        let order: Vec<String> = crate::migrations::discover(&dir.path().join("migrations"))
            .unwrap()
            .into_iter()
            .map(|m| m.name.split_once('_').unwrap().1.to_string())
            .collect();
        assert_eq!(order, ["create_zebras", "create_users", "create_apples"]);
    }
}
