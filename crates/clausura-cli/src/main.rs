use clap::{Parser, Subcommand};
use colored::*;
use commands::eval::EvalArgs;
use commands::init::InitArgs;
use commands::run::RunArgs;
use commands::snapshot::SnapshotArgs;
use std::io::{self, IsTerminal, Write};

mod commands;

#[derive(Parser)]
#[command(
    name = "clausura",
    version = clausura_core::build_info::VERSION_FULL,
    about = "CI-native agent CLI tool",
    long_about = "Clausura runs deterministic agent tasks in CI pipelines.\n\
                   \n\
                   EXAMPLES:\n  \
                   clausura init                            Scaffold .clausura.yaml and starter skill\n  \
                   clausura run --config .clausura.yaml    Run a task\n  \
                   clausura run --dry-run                   Validate config and print plan\n  \
                   clausura pricing --vendor openai        Show offline prices for a provider\n  \
                   clausura snapshot list                   List checkpoints\n  \
                   clausura eval --config eval.yaml         Effect-oriented evaluation\n  \
                   clausura --version                       Show version"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize .clausura.yaml and a starter skill for this repository
    Init(InitArgs),
    /// Run a Clausura task
    Run(Box<RunArgs>),
    /// Show bundled model prices and their source
    Pricing {
        /// List rates for a provider such as openai, anthropic or openrouter
        #[arg(long)]
        vendor: Option<String>,
        /// Show the Models.dev license
        #[arg(long, conflicts_with = "vendor")]
        license: bool,
    },
    /// Manage checkpoints
    Snapshot(SnapshotArgs),
    /// Effect-oriented evaluation across scenarios and config variants
    Eval(Box<EvalArgs>),
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    colored::control::set_override(std::io::stderr().is_terminal());

    let cli = Cli::parse();

    match cli.command {
        Commands::Init(args) => {
            commands::init::execute(args).map_err(|e| {
                eprintln!("{}: {}", "Error".red().bold(), e);
                e
            })?;
            Ok(())
        }
        Commands::Run(args) => {
            let exit_code = commands::run::execute(*args).await;
            std::process::exit(exit_code);
        }
        Commands::Pricing { vendor, license } => {
            let text = if license {
                clausura_core::pricing::LICENSE.to_owned()
            } else {
                clausura_core::pricing::list(vendor.as_deref()).unwrap_or_else(|error| {
                    eprintln!("{error}");
                    std::process::exit(3);
                })
            };
            if let Err(e) = io::stdout().lock().write_all(text.as_bytes()) {
                if e.kind() != io::ErrorKind::BrokenPipe {
                    return Err(e.into());
                }
            }
            Ok(())
        }
        Commands::Snapshot(args) => {
            commands::snapshot::execute(args).map_err(|e| {
                eprintln!("{}: {}", "Error".red().bold(), e);
                e
            })?;
            Ok(())
        }
        Commands::Eval(args) => commands::eval::execute(*args).await,
    }
}
