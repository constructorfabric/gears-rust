//! The expense-reports example's event broker: the event broker gear in
//! standalone mode, with users and workers authenticated by the shipped OIDC
//! plugin and authorized by the example's policy (`expense-pdp`).
//!
//! The gears it runs are linked in `registered_gears.rs`; what they do is
//! configured in `examples/event-broker-expense-reports/config/broker.yaml`.

mod registered_gears;

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use toolkit::bootstrap::{AppConfig, run_server};

#[derive(Parser)]
#[command(name = "expense-broker")]
#[command(about = "Expense-reports example - the event broker")]
#[command(version = env!("CARGO_PKG_VERSION"))]
struct Cli {
    /// Path to configuration file
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Log verbosity level (-v debug, -vv trace)
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the server
    Run,
    /// Load the configuration, then exit
    Check,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    let mut config = AppConfig::load_or_default(cli.config.as_ref())?;
    config.apply_cli_overrides(cli.verbose);

    match cli.command {
        None | Some(Commands::Run) => run_server(config).await?,
        Some(Commands::Check) => {}
    }
    Ok(())
}
