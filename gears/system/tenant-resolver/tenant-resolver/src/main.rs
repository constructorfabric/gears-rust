//! Dedicated tenant resolver (`--features oop_module`) with the static plugin.
//!
//! Connect to flight-control via `TOOLKIT_DIRECTORY_ENDPOINT` to resolve the
//! platform types registry for plugin publication and selection. With
//! `rest.enabled: true`, serve `/tenant-resolver/v1/platform` on the platform plane and
//! register in the directory for consumers without a local resolver.

mod registered_gears;

use clap::Parser;
use mimalloc::MiMalloc;
use std::path::PathBuf;
use toolkit::bootstrap::oop::{OopRunOptions, run_oop_with_options};

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

/// `tenant-resolver` `OoP` gear.
#[derive(Parser)]
#[command(name = "tenant-resolver-oop")]
#[command(about = "tenant-resolver - the dedicated remote tenant resolver role")]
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
        gear_name: "tenant-resolver".to_owned(),
        config_path: cli.config,
        verbose: cli.verbose,
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        ..Default::default()
    };

    run_oop_with_options(opts).await
}
