//! Out-of-process entrypoint for an `api-contracts-consumer` worker WITHOUT a local
//! `AuthN` resolver (feature `oop_remote_authn`).
//!
//! The same consumer gear as `api-contracts-consumer-oop`, but tenant-plane
//! authentication goes to the dedicated remote resolver found in the directory,
//! through the `authn-bridge` gear: no `authn-resolver`, no plugin and no catalogue
//! are linked. `GET /api-contracts-consumer/v1/whoami` answers the subject and tenant
//! this worker authenticated, without a downstream call.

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
