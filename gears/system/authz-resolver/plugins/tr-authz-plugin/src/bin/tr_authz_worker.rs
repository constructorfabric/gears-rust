//! E2E worker (`--features e2e_worker`) serving `/authz-resolver/v1/evaluate` on the
//! platform plane. With no local tenant resolver linked, `#[toolkit::consumes]` routes
//! hierarchy reads to the dedicated resolver via the directory.
//! `toolkit::bootstrap::oop::run_oop_with_options` handles the worker lifecycle.

// Links the gears this process runs, so their `inventory` registrations are
// present: authz-resolver and the plugin. No tenant resolver.
use authz_resolver as _;
use tr_authz_plugin as _;

use clap::Parser;
use toolkit::bootstrap::oop::{OopRunOptions, run_oop_with_options};

#[derive(Parser)]
#[command(
    name = "tr-authz-worker",
    about = "authz-resolver with the tenant-hierarchy plugin, without a tenant resolver",
    version = env!("CARGO_PKG_VERSION")
)]
struct Cli {
    #[arg(short, long, help = "Path to the configuration file")]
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
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    run_oop_with_options(OopRunOptions {
        // The directory name the instance registers under, which is also the
        // `gears.<name>` key the bootstrap reads: authz-resolver's own name.
        gear_name: "authz-resolver".to_owned(),
        config_path: cli.config,
        verbose: cli.verbose,
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        ..OopRunOptions::default()
    })
    .await
}
