use anyhow::{Context as _, Result};
use clap::{Parser, Subcommand};
use colored::*;
use std::process::{Command, ExitStatus};

mod check;
mod config;
mod db;
mod deploy;
mod generate;
mod migrations;
mod openapi;

#[derive(Parser)]
#[command(name = "chopin")]
#[command(about = "🎹 Chopin: Ultra-low-latency HTTP Framework CLI", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Create a new Chopin project
    New {
        /// Name of the project
        name: String,
    },
    /// Start development server
    Dev,
    /// Build for production
    Build,
    /// Database migrations
    Migrate {
        #[command(subcommand)]
        command: MigrateCommands,
    },
    /// Run benchmarks
    Bench,
    /// Database utilities
    Db {
        #[command(subcommand)]
        command: DbCommands,
    },
    /// Generate scaffolding
    Generate {
        #[command(subcommand)]
        command: GenerateCommands,
    },
    /// Run architectural linter
    Check,
    /// Generate an optimized Dockerfile for deployment
    Deploy {
        /// Type of deployment to generate (e.g. docker)
        target: String,
    },
    /// Scrape the routes to generate an OpenAPI spec
    Openapi,
}

#[derive(Subcommand)]
enum GenerateCommands {
    /// Generate a new app module (models, services, errors, handlers)
    App {
        /// Name of the app (e.g., "todos", "auth")
        name: String,
    },
    /// Generate a new handler function
    Handler {
        /// Name of the app to add this handler to
        app: String,
        /// Name of the handler function
        name: String,
    },
    /// Generate a complete authentication module (User model, register/login/logout/refresh)
    Auth,
    /// Generate a model struct + migration from field definitions
    ///
    /// Usage: chopin generate model User name:string email:string age:i32
    Model {
        /// Model name in PascalCase (e.g., "User")
        name: String,
        /// Field definitions as name:type pairs
        #[arg(required = true)]
        fields: Vec<String>,
        /// Overwrite an existing model file
        #[arg(long)]
        force: bool,
    },
    /// Generate a full CRUD scaffold: model, migration, services, handlers, errors
    ///
    /// Usage: chopin generate scaffold Post title:String body:String published:bool
    Scaffold {
        /// Model name in PascalCase (e.g., "Post")
        name: String,
        /// Field definitions as name:type pairs (e.g. title:String body:text published:bool)
        #[arg(required = true)]
        fields: Vec<String>,
    },
}

#[derive(Subcommand)]
enum DbCommands {
    /// Open an interactive Postgres shell
    Shell,
    /// Dump database data to a file
    Dump {
        /// Output file path
        #[arg(short, long, default_value = "dump.sql")]
        file: String,
    },
    /// Restore database from a dump file
    Restore {
        /// Input file path
        #[arg(short, long)]
        file: String,
    },
    /// Run the seed script (src/db/seeds.rs compiled into the binary as `chopin_seeds::run`)
    Seed,
}

#[derive(Subcommand)]
enum MigrateCommands {
    /// Show migration status
    Status,
    /// Run pending migrations
    Up,
    /// Rollback migrations
    Down {
        #[arg(default_value_t = 1)]
        steps: u32,
    },
    /// Generate a new migration (migrations/{UTC timestamp}_{name}/{up,down}.sql)
    Generate { name: String },
}

/// A child process (cargo, psql, pg_dump, …) exited unsuccessfully.
/// `chopin` exits with the same status code.
#[derive(Debug)]
struct ChildFailed {
    program: String,
    status: ExitStatus,
}

impl std::fmt::Display for ChildFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "`{}` failed ({})", self.program, self.status)
    }
}

impl std::error::Error for ChildFailed {}

impl ChildFailed {
    fn exit_code(&self) -> i32 {
        if let Some(code) = self.status.code() {
            return if code == 0 { 1 } else { code };
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            if let Some(signal) = self.status.signal() {
                return 128 + signal;
            }
        }
        1
    }
}

/// Run `cmd` with inherited stdio and turn a non-zero exit into an error.
fn run_child(cmd: &mut Command) -> Result<()> {
    let program = cmd.get_program().to_string_lossy().into_owned();
    let status = cmd
        .status()
        .with_context(|| format!("failed to run `{program}`"))?;
    if status.success() {
        Ok(())
    } else {
        Err(ChildFailed { program, status }.into())
    }
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    if let Err(err) = run(cli) {
        if let Some(child) = err.downcast_ref::<ChildFailed>() {
            eprintln!("{} {}", "✗".red().bold(), child);
            std::process::exit(child.exit_code());
        }
        eprintln!("{} {:#}", "Error:".red().bold(), err);
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Commands::New { name } => {
            println!("{} Creating new project: {}", "🎹".bold(), name.green());
            generate::create_project(&std::env::current_dir()?, &name)?;
            println!(
                "{} Project {} created successfully!",
                "✓".green().bold(),
                name
            );
            println!("\nNext steps:");
            println!("  cd {}", name);
            println!("  cargo run\n");
        }
        Commands::Dev => {
            println!(
                "{} Starting {} development server with hot-reload...",
                "🚀".bold(),
                "Chopin".cyan()
            );
            // Try cargo-watch first, fall back to plain cargo run.
            let has_cargo_watch = Command::new("cargo")
                .args(["watch", "--version"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);

            if has_cargo_watch {
                println!(
                    "  {} Using {} for hot-reload (watching src/)",
                    "→".cyan(),
                    "cargo-watch".green()
                );
                run_child(Command::new("cargo").args(["watch", "-x", "run", "-w", "src"]))?;
            } else {
                println!(
                    "  {} {} not found — falling back to plain cargo run",
                    "⚠".yellow(),
                    "cargo-watch".bold()
                );
                println!(
                    "  {} Install it: {}",
                    "→".cyan(),
                    "cargo install cargo-watch".green()
                );
                run_child(Command::new("cargo").arg("run"))?;
            }
        }
        Commands::Build => {
            println!(
                "{} Building for production (release profile)...",
                "🏗️".bold()
            );
            run_child(Command::new("cargo").args(["build", "--release"]))?;
        }
        Commands::Migrate { command } => {
            let project_dir = std::env::current_dir()?;
            migrations::run_migration_command(&project_dir, command)?;
        }
        Commands::Db { command } => {
            let project_dir = std::env::current_dir()?;
            let cfg = config::ChopinConfig::load(&project_dir)?;
            let db_url = &cfg.database.url;
            match command {
                DbCommands::Shell => {
                    println!("{} Opening database shell...", "🐚".bold());
                    run_child(&mut db::pg_tool_command("psql", db_url)?)?;
                }
                DbCommands::Dump { file } => {
                    println!("{} Dumping data to {}...", "💾".bold(), file.yellow());
                    let mut cmd = db::pg_tool_command("pg_dump", db_url)?;
                    cmd.arg("-f").arg(&file);
                    run_child(&mut cmd)?;
                }
                DbCommands::Restore { file } => {
                    println!("{} Restoring data from {}...", "📥".bold(), file.yellow());
                    let mut cmd = db::pg_tool_command("psql", db_url)?;
                    // Without ON_ERROR_STOP psql exits 0 even when statements fail.
                    cmd.args(["-X", "-v", "ON_ERROR_STOP=1", "-f"]).arg(&file);
                    run_child(&mut cmd)?;
                }
                DbCommands::Seed => {
                    println!("{} Running seed script...", "🌱".bold());
                    // Build then exec the project binary with CHOPIN_SEED=1 env var.
                    // The project's main.rs should check this env var and call its
                    // seed function before returning.
                    run_child(
                        Command::new("cargo")
                            .args(["run", "--", "--seed"])
                            .env("CHOPIN_SEED", "1"),
                    )?;
                    println!("{} Seed complete.", "✓".green().bold());
                }
            }
        }
        Commands::Generate { command } => {
            let project_dir = std::env::current_dir()?;
            match command {
                GenerateCommands::Auth => generate::generate_auth(&project_dir)?,
                GenerateCommands::App { name } => generate::generate_app(&project_dir, &name)?,
                GenerateCommands::Handler { app, name } => {
                    generate::generate_handler(&project_dir, &app, &name)?
                }
                GenerateCommands::Model {
                    name,
                    fields,
                    force,
                } => generate::generate_model(&project_dir, &name, &fields, force)?,
                GenerateCommands::Scaffold { name, fields } => {
                    generate::generate_scaffold(&project_dir, &name, &fields)?
                }
            }
        }
        Commands::Check => {
            let project_dir = std::env::current_dir()?;
            check::run_checks(&project_dir)?;
        }
        Commands::Deploy { target } => {
            if target == "docker" {
                let project_dir = std::env::current_dir()?;
                deploy::generate_dockerfile(&project_dir)?;
            } else {
                anyhow::bail!("unknown deploy target '{}'. Try: 'docker'", target);
            }
        }
        Commands::Openapi => {
            let project_dir = std::env::current_dir()?;
            openapi::generate_openapi(&project_dir)?;
        }
        Commands::Bench => {
            println!("{} Running benchmarks...", "🔥".bold());
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_child_propagates_failure() {
        let err = run_child(Command::new("sh").args(["-c", "exit 3"])).unwrap_err();
        let failed = err.downcast_ref::<ChildFailed>().expect("ChildFailed");
        assert_eq!(failed.exit_code(), 3);
    }

    #[test]
    fn run_child_success() {
        run_child(Command::new("sh").args(["-c", "exit 0"])).unwrap();
    }

    #[test]
    fn run_child_missing_program_is_an_error() {
        assert!(run_child(&mut Command::new("chopin-definitely-not-a-program")).is_err());
    }
}
