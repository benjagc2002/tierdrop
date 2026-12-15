use clap::{Parser, Subcommand};
use std::process::ExitCode;
use tierdrop_core::{path::which, Provider};

#[derive(Parser)]
#[command(
    name = "tierdrop",
    version,
    about = "Run coding-agent CLIs in parallel, free tiers first, with automatic fallback"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run a task, falling back down the ladder on quota exhaustion or hangs
    Run {
        /// The task prompt
        prompt: String,
        /// Providers to try in order, e.g. claude,codex,gemini,opencode
        #[arg(long, value_delimiter = ',', value_parser = clap::value_parser!(Provider))]
        ladder: Vec<Provider>,
        /// Spending cap in USD for this task
        #[arg(long, value_name = "USD")]
        budget: Option<f64>,
    },
    /// Check which provider CLIs are installed (no network)
    Doctor,
    /// Show a cost and reliability report of past runs
    Report,
}

fn doctor() -> ExitCode {
    for p in Provider::ALL {
        match which(p.binary()) {
            Some(path) => println!("{:<9} found    {}", p.name(), path.display()),
            None => println!("{:<9} missing  ({} not on PATH)", p.name(), p.binary()),
        }
    }
    ExitCode::SUCCESS
}

fn not_implemented(what: &str) -> ExitCode {
    eprintln!("tierdrop {what}: not implemented yet");
    ExitCode::from(2)
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Run { .. } => not_implemented("run"),
        Command::Doctor => doctor(),
        Command::Report => not_implemented("report"),
    }
}
