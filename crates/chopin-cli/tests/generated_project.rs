//! End-to-end tests: drive the `chopin` binary like a user would.
//!
//! Both tests are `#[ignore]`d by default because they are slow (the first
//! one compiles a whole generated project) or need PostgreSQL:
//!
//! ```text
//! cargo test -p chopin-cli -- --ignored
//! ```
//!
//! * `generated_project_compiles` runs `chopin new` and every generator, points
//!   the generated Cargo.toml at this workspace's crates through
//!   `[patch.crates-io]`, and runs `cargo check --all-targets` on it.
//! * `generated_migrations_apply` runs the generators, then `chopin migrate
//!   up / status / down` against a throw-away database. Connection settings
//!   come from `PG_HOST`, `PG_PORT`, `PG_USER`, `PG_PASSWORD` (defaults:
//!   `localhost`, `5432`, `chopin`, `chopin`); the user needs CREATEDB.
use chopin_pg::{PgConfig, PgConnection};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const CHOPIN: &str = env!("CARGO_BIN_EXE_chopin-cli");

/// Framework crates a generated project may depend on (directly or not).
const PATCHED_CRATES: &[&str] = &[
    "chopin-core",
    "chopin-macros",
    "chopin-pg",
    "chopin-orm",
    "chopin-orm-macro",
    "chopin-auth",
];

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap()
}

fn run_chopin(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(CHOPIN);
    cmd.current_dir(dir)
        .args(args)
        .env_remove("DATABASE_URL")
        .env("NO_COLOR", "1");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to run chopin")
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Run `chopin <args>` in `dir` and assert it succeeds; returns its output.
fn chopin_ok(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> String {
    let output = run_chopin(dir, args, envs);
    let out = text(&output);
    assert!(
        output.status.success(),
        "`chopin {}` failed ({}):\n{out}",
        args.join(" "),
        output.status
    );
    out
}

/// `chopin new` + every generator. Returns the project directory.
fn generate_project(parent: &Path) -> PathBuf {
    chopin_ok(parent, &["new", "demo_app"], &[]);
    let project = parent.join("demo_app");
    chopin_ok(
        &project,
        &[
            "generate",
            "model",
            "Product",
            "name:string",
            "price:f64",
            "stock:i32",
            "sku:string?",
        ],
        &[],
    );
    chopin_ok(
        &project,
        &[
            "generate",
            "scaffold",
            "BlogPost",
            "title:string",
            "body:text",
            "published:bool",
            "views:i64",
            "rating:f32?",
            "score:f64?",
            "likes:int?",
            "pinned:bool?",
            "reach:bigint?",
        ],
        &[],
    );
    chopin_ok(&project, &["generate", "auth"], &[]);
    chopin_ok(&project, &["generate", "app", "inventory"], &[]);
    chopin_ok(&project, &["generate", "handler", "inventory", "ping"], &[]);
    chopin_ok(&project, &["generate", "handler", "auth", "health"], &[]);
    project
}

#[test]
#[ignore = "slow: compiles a generated project (run with --ignored)"]
fn generated_project_compiles() {
    let tmp = tempfile::tempdir().unwrap();
    let project = generate_project(tmp.path());

    // The generated dependencies must be the version this CLI ships with.
    let cargo_toml = std::fs::read_to_string(project.join("Cargo.toml")).unwrap();
    let manifest: toml::Table = cargo_toml.parse().unwrap();
    let deps = manifest["dependencies"].as_table().unwrap();
    for krate in [
        "chopin-core",
        "chopin-macros",
        "chopin-pg",
        "chopin-orm",
        "chopin-auth",
    ] {
        assert_eq!(
            deps.get(krate).and_then(|v| v.as_str()),
            Some(env!("CARGO_PKG_VERSION")),
            "{krate} missing or wrong version in generated Cargo.toml:\n{cargo_toml}"
        );
    }

    // Resolve the chopin crates to this worktree, keeping the generated
    // version requirements (a patch only applies when they match).
    let root = workspace_root();
    let mut patched = cargo_toml.clone();
    patched.push_str("\n[workspace]\n\n[patch.crates-io]\n");
    for krate in PATCHED_CRATES {
        let path = root.join("crates").join(krate);
        patched.push_str(&format!(
            "{krate} = {{ path = {:?} }}\n",
            path.display().to_string()
        ));
    }
    std::fs::write(project.join("Cargo.toml"), patched).unwrap();
    // Same third-party versions as the workspace (and no network needed when
    // they are already in the local cargo cache).
    std::fs::copy(root.join("Cargo.lock"), project.join("Cargo.lock")).unwrap();

    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let target_dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("generated-project-target");
    let output = Command::new(cargo)
        .current_dir(&project)
        .args(["check", "--all-targets", "--message-format=short"])
        .env("CARGO_TARGET_DIR", &target_dir)
        .env_remove("RUSTFLAGS")
        .output()
        .expect("failed to run cargo");
    let out = text(&output);
    assert!(
        output.status.success(),
        "generated project does not compile:\n{out}"
    );

    // Only dead-code warnings are expected (e.g. `auth::services::init` is
    // not called until the user wires it into main.rs).
    let unexpected: Vec<&str> = out
        .lines()
        .filter(|l| l.contains("warning:"))
        .filter(|l| !l.contains("generated") && !l.contains("never"))
        .collect();
    assert!(
        unexpected.is_empty(),
        "unexpected warnings in generated code:\n{}",
        unexpected.join("\n")
    );
}

// ─── Database test ──────────────────────────────────────────────────────────

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn url_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// A throw-away database, dropped on drop.
struct TestDb {
    host: String,
    port: u16,
    user: String,
    password: String,
    name: String,
}

impl TestDb {
    fn create() -> Self {
        let host = env_or("PG_HOST", "localhost");
        let port: u16 = env_or("PG_PORT", "5432").parse().expect("PG_PORT");
        let user = env_or("PG_USER", "chopin");
        let password = env_or("PG_PASSWORD", "chopin");
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let name = format!("chopin_cli_e2e_{}_{}", std::process::id(), nanos);
        let db = Self {
            host,
            port,
            user,
            password,
            name,
        };
        let mut admin = db.connect("postgres");
        admin
            .execute_batch(&format!("CREATE DATABASE {}", db.name))
            .expect("CREATE DATABASE (does the user have CREATEDB?)");
        db
    }

    fn connect(&self, database: &str) -> PgConnection {
        let config = PgConfig::new(&self.host, self.port, &self.user, &self.password, database);
        PgConnection::connect(&config).unwrap_or_else(|e| {
            panic!(
                "cannot connect to PostgreSQL at {}:{} as {} ({e}); set PG_HOST/PG_PORT/PG_USER/PG_PASSWORD",
                self.host, self.port, self.user
            )
        })
    }

    fn url(&self) -> String {
        format!(
            "postgres://{}:{}@{}:{}/{}",
            url_encode(&self.user),
            url_encode(&self.password),
            self.host,
            self.port,
            self.name
        )
    }

    /// Does `relation` exist in the test database?
    fn has_table(&self, relation: &str) -> bool {
        let mut conn = self.connect(&self.name);
        let rows = conn
            .query_simple(&format!("SELECT to_regclass('{relation}') IS NOT NULL"))
            .unwrap();
        rows[0].get_bool(0).unwrap().unwrap()
    }

    fn scalar_i64(&self, sql: &str) -> i64 {
        let mut conn = self.connect(&self.name);
        let rows = conn.query_simple(sql).unwrap();
        rows[0].get_i64(0).unwrap().unwrap()
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let mut admin = self.connect("postgres");
        let _ = admin.execute_batch(&format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.name
        ));
    }
}

#[test]
#[ignore = "needs PostgreSQL (PG_HOST/PG_PORT/PG_USER/PG_PASSWORD); run with --ignored"]
fn generated_migrations_apply() {
    let db = TestDb::create();
    let url = db.url();
    let env: &[(&str, &str)] = &[("DATABASE_URL", url.as_str())];

    let tmp = tempfile::tempdir().unwrap();
    let project = generate_project(tmp.path());
    let migrations = project.join("migrations");

    // `migrate generate` needs no database, writes the directory layout, and
    // its file may hold several statements (simple-query protocol).
    chopin_ok(
        &project,
        &["migrate", "generate", "seed_categories"],
        &[("DATABASE_URL", "postgres://nobody:x@127.0.0.1:1/none")],
    );
    let seed_dir = std::fs::read_dir(&migrations)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().ends_with("_seed_categories"))
        .expect("migrate generate must create a directory");
    std::fs::write(
        seed_dir.join("up.sql"),
        "CREATE TABLE categories (id INT PRIMARY KEY, name TEXT NOT NULL);\n\
         INSERT INTO categories VALUES (1, 'books');\n\
         INSERT INTO categories VALUES (2, 'music');\n",
    )
    .unwrap();
    std::fs::write(seed_dir.join("down.sql"), "DROP TABLE categories;\n").unwrap();

    // A legacy flat-layout migration is still picked up (and ordered first).
    std::fs::write(
        migrations.join("20000101000000_legacy.up.sql"),
        "CREATE TABLE legacy_things (id INT);\nINSERT INTO legacy_things VALUES (1);\n",
    )
    .unwrap();
    std::fs::write(
        migrations.join("20000101000000_legacy.down.sql"),
        "DROP TABLE legacy_things;\n",
    )
    .unwrap();

    let status = chopin_ok(&project, &["migrate", "status"], env);
    assert_eq!(status.matches("[Pending]").count(), 5, "{status}");

    // Two concurrent runs: the advisory lock serialises them, so each
    // migration is applied exactly once and neither run fails.
    let spawn_up = || {
        Command::new(CHOPIN)
            .current_dir(&project)
            .args(["migrate", "up"])
            .env("DATABASE_URL", &url)
            .env("NO_COLOR", "1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let (a, b) = (spawn_up(), spawn_up());
    let (a, b) = (a.wait_with_output().unwrap(), b.wait_with_output().unwrap());
    assert!(a.status.success(), "{}", text(&a));
    assert!(b.status.success(), "{}", text(&b));
    assert_eq!(
        db.scalar_i64("SELECT count(*) FROM chopin_orm_migrations"),
        5
    );

    for table in [
        "legacy_things",
        "products",
        "blog_posts",
        "users",
        "revoked_tokens",
        "categories",
    ] {
        assert!(db.has_table(table), "{table} should exist after migrate up");
    }
    assert_eq!(db.scalar_i64("SELECT count(*) FROM categories"), 2);

    let status = chopin_ok(&project, &["migrate", "status"], env);
    assert_eq!(status.matches("[Applied]").count(), 5, "{status}");
    assert!(!status.contains("[Pending]"), "{status}");
    // Ledger order follows the version prefix.
    let order: Vec<&str> = status
        .lines()
        .filter_map(|l| l.trim().strip_prefix("- "))
        .map(|l| l.split_whitespace().next().unwrap())
        .collect();
    let mut sorted = order.clone();
    sorted.sort();
    assert_eq!(order, sorted);

    let again = chopin_ok(&project, &["migrate", "up"], env);
    assert!(again.contains("No pending migrations"), "{again}");

    // A failing migration is rolled back as a whole and exits non-zero.
    chopin_ok(&project, &["migrate", "generate", "broken"], &[]);
    let broken_dir = std::fs::read_dir(&migrations)
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.to_string_lossy().ends_with("_broken"))
        .unwrap();
    std::fs::write(
        broken_dir.join("up.sql"),
        "CREATE TABLE half_done (id INT);\nSELECT * FROM table_that_does_not_exist;\n",
    )
    .unwrap();
    let failed = run_chopin(&project, &["migrate", "up"], env);
    assert!(!failed.status.success(), "broken migration must fail");
    assert!(
        text(&failed).contains("table_that_does_not_exist"),
        "{}",
        text(&failed)
    );
    assert!(
        !db.has_table("half_done"),
        "partial migration was committed"
    );
    assert_eq!(
        db.scalar_i64("SELECT count(*) FROM chopin_orm_migrations"),
        5
    );
    std::fs::remove_dir_all(&broken_dir).unwrap();

    // Roll back the two newest, then everything.
    let down = chopin_ok(&project, &["migrate", "down", "2"], env);
    assert!(down.contains("rolled back 2"), "{down}");
    assert!(!db.has_table("categories"));
    assert!(!db.has_table("users"));
    assert!(db.has_table("blog_posts"));
    assert_eq!(
        db.scalar_i64("SELECT count(*) FROM chopin_orm_migrations"),
        3
    );

    chopin_ok(&project, &["migrate", "down", "10"], env);
    for table in ["legacy_things", "products", "blog_posts"] {
        assert!(!db.has_table(table), "{table} should be dropped");
    }
    assert_eq!(
        db.scalar_i64("SELECT count(*) FROM chopin_orm_migrations"),
        0
    );
    let status = chopin_ok(&project, &["migrate", "status"], env);
    assert_eq!(status.matches("[Pending]").count(), 5, "{status}");
}
