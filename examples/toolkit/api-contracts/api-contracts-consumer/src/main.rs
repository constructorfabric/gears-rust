//! Standalone out-of-process entrypoint for the `api-contracts-consumer` gear
//! (the `OoP` bootstrap path shared by Profile 2 and Profile 3).
//!
//! Built only with `--features oop_module` (see `Cargo.toml`). Runs the gear as
//! its own `OoP` unit: connects to flight-control's `DirectoryService` (via
//! `TOOLKIT_DIRECTORY_ENDPOINT`), registers its REST endpoint, authenticates
//! tenant-plane requests locally (embedded authn stack), and serves
//! `POST /api-contracts-consumer/v1/charge`. That handler resolves the
//! `PaymentApi` contract from the `ClientHub` — wired by `#[toolkit::consumes]` to
//! a directory-resolving REST client — and forwards the charge to the
//! `api-contracts` PROVIDER unit over REST (`OoP` gear-to-gear).
//!
//! `publish-gts --registry <uri>` publishes the GTS documents of the linked
//! gears (the embedded authn stack) to a remote types-registry and exits: the
//! deployment step a worker runs against Flight Control, over its internal
//! listener with mTLS in the TLS configuration (ADR-0013).

mod registered_gears;

use clap::{Parser, Subcommand};
use mimalloc::MiMalloc;
use std::path::PathBuf;
use toolkit::bootstrap::oop::{OopRunOptions, oop_publication_config, run_oop_with_options};
use toolkit::bootstrap::{PublishGtsOptions, run_publish_gts};

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

/// `api-contracts-consumer` `OoP` gear.
#[derive(Parser)]
#[command(name = "api-contracts-consumer-oop")]
#[command(about = "api-contracts-consumer - resolves PaymentApi from another OoP unit over REST")]
#[command(version = env!("CARGO_PKG_VERSION"))]
struct Cli {
    /// Path to configuration file.
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Log verbosity level (-v debug, -vv trace).
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Serve the gear (the default).
    Run,
    /// Publish every linked gear's GTS documents to a remote types-registry
    /// and exit (a deployment step; runs no gear).
    PublishGts {
        /// Base URI of the remote types-registry.
        #[arg(long)]
        registry: String,
        /// Overall timeout, such as `30s` or `2m` (at most 10m).
        #[arg(long, default_value = "2m", value_parser = parse_timeout)]
        timeout: std::time::Duration,
    },
}

/// `publish-gts --timeout`, held to the shared maximum.
fn parse_timeout(text: &str) -> Result<std::time::Duration, String> {
    toolkit::gts_publication::parse_publication_budget("--timeout", text)
        .map_err(|e| format!("{e:#}"))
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

    if let Some(Commands::PublishGts { registry, timeout }) = cli.command {
        return run_publish_gts(
            oop_publication_config(&opts)?,
            PublishGtsOptions {
                registry_endpoint: registry,
                deadline: timeout,
            },
        )
        .await;
    }
    run_oop_with_options(opts).await
}
