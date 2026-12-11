//! Standalone out-of-process entrypoint for the dedicated remote `AuthN` role.
//!
//! Built only with `--features oop_module`. Runs the `authn-resolver` gear as its
//! own `OoP` unit: connects to flight-control's `DirectoryService` (via
//! `TOOLKIT_DIRECTORY_ENDPOINT`), and with `rest.enabled: true` in its config serves
//! `/authn-resolver/v1` at internal visibility and registers itself in the
//! directory, so workers without a local resolver authenticate through it. The
//! plugin is the static one. Plugin publication and selection go to the platform's
//! types registry, resolved through the directory like the resolver itself.

mod registered_gears;

use clap::Parser;
use mimalloc::MiMalloc;
use std::path::PathBuf;
use toolkit::bootstrap::oop::{OopRunOptions, run_oop_with_options};

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

/// `authn-resolver` `OoP` gear.
#[derive(Parser)]
#[command(name = "authn-resolver-oop")]
#[command(about = "authn-resolver - the dedicated remote AuthN role")]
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
        gear_name: "authn-resolver".to_owned(),
        config_path: cli.config,
        verbose: cli.verbose,
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        ..Default::default()
    };

    run_oop_with_options(opts).await
}
