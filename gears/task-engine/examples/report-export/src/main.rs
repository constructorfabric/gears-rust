//! The example worker as a process of its own (`--features oop_module`).
//!
//! It finds the engine in the directory (`TOOLKIT_DIRECTORY_ENDPOINT`) and
//! signs in there with its client credentials.
//! `config/oop-task-engine-worker.yaml` is a configuration for one host.

mod registered_gears;

use std::path::PathBuf;

use clap::Parser;
use mimalloc::MiMalloc;
use toolkit::bootstrap::oop::{OopRunOptions, run_oop_with_options};

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

#[derive(Parser)]
#[command(name = "task-engine-example-worker")]
#[command(about = "Task Engine example - the report export worker as its own process")]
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
        gear_name: "task-engine-example".to_owned(),
        config_path: cli.config,
        verbose: cli.verbose,
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        ..OopRunOptions::default()
    })
    .await
}
