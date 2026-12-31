//! The Task Engine as a process of its own (`--features oop_module`).
//!
//! It serves the REST API of the engine and runs its background work, as
//! the engine does inside another server. The rest of the platform is found
//! in the directory (`TOOLKIT_DIRECTORY_ENDPOINT`): the Types Registry, the
//! policy decision point and the `AuthN` resolver, and with the feature
//! `oop_cluster` the cluster gear. The process is ready when they are there.
//!
//! `config/oop-task-engine.yaml` is a configuration for one host.

mod authn_bridge;
mod registered_gears;

use std::path::PathBuf;

use clap::Parser;
use mimalloc::MiMalloc;
use toolkit::bootstrap::oop::{OopRunOptions, run_oop_with_options};

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[derive(Parser)]
#[command(name = "task-engine-oop")]
#[command(about = "Task Engine - the engine as its own process")]
#[command(version = env!("CARGO_PKG_VERSION"))]
struct Cli {
    /// Path to the configuration file.
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Log verbosity (-v debug, -vv trace).
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    run_oop_with_options(OopRunOptions {
        gear_name: "task-engine".to_owned(),
        config_path: cli.config,
        verbose: cli.verbose,
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        ..OopRunOptions::default()
    })
    .await
}
