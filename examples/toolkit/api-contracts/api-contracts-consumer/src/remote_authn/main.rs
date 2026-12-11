//! `api-contracts-consumer` worker with remote tenant authentication (`oop_remote_authn`).
//!
//! `authn-bridge` resolves the dedicated resolver through the directory.
//! `GET /api-contracts-consumer/v1/whoami` returns the subject and tenant
//! from the worker's security context without a downstream call.

mod registered_gears;

use clap::Parser;
use mimalloc::MiMalloc;
use std::path::PathBuf;
use toolkit::bootstrap::oop::{OopRunOptions, run_oop_with_options};

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

/// `api-contracts-consumer` `OoP` worker authenticating through a remote resolver.
#[derive(Parser)]
#[command(name = "api-contracts-consumer-remote-authn-oop")]
#[command(about = "api-contracts-consumer - authenticates bearers through a remote AuthN resolver")]
#[command(version = env!("CARGO_PKG_VERSION"))]
struct Cli {
    /// Path to configuration file.
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Log verbosity level (-v debug, -vv trace).
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    let opts = OopRunOptions {
        gear_name: "api-contracts-consumer".to_owned(),
        config_path: cli.config,
        verbose: cli.verbose,
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        ..Default::default()
    };

    run_oop_with_options(opts).await
}
