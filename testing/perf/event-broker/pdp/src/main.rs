// Derived from PR #6172 (eb-oop-showcase); keep on merge: the trimmed perf-pdp is the deliverable.
//! The EB performance suite's authorization plane: authz-resolver with the
//! suite's policy plugin (`perf-pdp`), out of process.
//!
//! It serves `/authz-resolver/v1/evaluate` on the platform plane only; the
//! broker asks it with the platform credential. It registers in the Directory
//! as `authz-resolver`, publishes its plugin instance to the platform registry
//! and finds it there.
//!
//! The gears it runs are linked in `registered_gears.rs`; what they do is
//! configured in `testing/perf/event-broker/config/policy.yaml`. Everything
//! else (the listener and its probes, registration, publication, shutdown) is
//! `toolkit::bootstrap::oop::run_oop_with_options`, so this file has no loop,
//! retry or sleep.

mod registered_gears;

use clap::Parser;
use toolkit::bootstrap::oop::{OopRunOptions, run_oop_with_options};

// Help text is given as `help = "..."` strings rather than doc comments: clap
// re-emits doc comments as string literals, which the workspace's doc lints
// then check as documentation.
#[derive(Parser)]
#[command(
    name = "perf-pdp",
    about = "EB performance suite - the authorization plane",
    version = env!("CARGO_PKG_VERSION")
)]
struct Cli {
    #[arg(
        short,
        long,
        help = "Path to the configuration file. Falls back to TOOLKIT_CONFIG_PATH"
    )]
    config: Option<std::path::PathBuf>,

    #[arg(
        short,
        long,
        action = clap::ArgAction::Count,
        help = "Log verbosity (-v debug, -vv trace)"
    )]
    verbose: u8,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();

    run_oop_with_options(OopRunOptions {
        // The Directory name the instance registers under, which is also the
        // `gears.<name>` key the bootstrap reads: authz-resolver's own name.
        gear_name: "authz-resolver".to_owned(),
        config_path: cli.config,
        verbose: cli.verbose,
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        ..OopRunOptions::default()
    })
    .await?;
    Ok(())
}
