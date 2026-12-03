// Copied from PR #6172 (eb-oop-showcase). temporary: replaced when #6172 merges.
//! Event Broker executable with process-owned cluster coordination.

#[cfg_attr(
    test,
    expect(
        dead_code,
        unused_imports,
        reason = "the cluster_memory integration target consumes the private backend test hooks"
    )
)]
mod cluster_memory;
/// Offline validation and runtime client wiring for the Event Broker process.
mod composition;
#[cfg(feature = "e2e-flight-control")]
mod flight_control_auth;
mod registered_gears;

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use toolkit::bootstrap::{
    OopRunOptions, PublishGtsOptions, oop::oop_publication_config, run_oop_with_composition,
    run_publish_gts,
};

#[derive(Parser)]
#[command(name = "cf-gears-event-broker-server", about = "Event Broker", version)]
struct Cli {
    /// Path to configuration file
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Log verbosity level (-v debug, -vv trace)
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,

    /// Authenticate tenant requests with the local test flight-control process.
    #[cfg(feature = "e2e-flight-control")]
    #[arg(long)]
    e2e_flight_control: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the server
    Run,
    /// Validate the effective broker configuration offline
    Check,
    /// Publish every linked gear's GTS documents to a remote types-registry and
    /// exit (a deployment step; runs no gear). Copied with the #6172 auth path and
    /// unused by the performance suite; it leaves with the rest of that copy.
    PublishGts {
        /// Base URI of the remote types-registry
        #[arg(long)]
        registry: String,
        /// Overall timeout, such as `30s`, `2m` or `10m` (at most 10m); a nonzero exit when it
        /// passes
        #[arg(long, default_value = "2m", value_parser = parse_timeout)]
        timeout: std::time::Duration,
    },
}

/// `publish-gts --timeout`: the `gts_publication.timeout` format, held to the shared maximum.
fn parse_timeout(text: &str) -> Result<std::time::Duration, String> {
    toolkit::gts_publication::parse_publication_budget("--timeout", text)
        .map_err(|e| format!("{e:#}"))
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let mut options = OopRunOptions {
        gear_name: "event-broker".to_owned(),
        verbose: cli.verbose,
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        ..OopRunOptions::default()
    };
    if let Some(config) = cli.config {
        options.config_path = Some(config);
    }
    if matches!(cli.command, Some(Commands::Check)) {
        composition::check(&oop_publication_config(&options)?)?;
        return Ok(());
    }
    if let Some(Commands::PublishGts { registry, timeout }) = cli.command {
        return run_publish_gts(
            oop_publication_config(&options)?,
            PublishGtsOptions {
                registry_endpoint: registry,
                deadline: timeout,
            },
        )
        .await;
    }
    #[cfg(feature = "e2e-flight-control")]
    if cli.e2e_flight_control {
        return Ok(Box::pin(run_oop_with_composition(options, composition::compose_e2e)).await?);
    }
    Ok(Box::pin(run_oop_with_composition(
        options,
        composition::compose_production,
    ))
    .await?)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    #[test]
    fn the_publish_gts_timeout_accepts_two_minutes_and_refuses_more_than_ten() {
        assert_eq!(super::parse_timeout("2m"), Ok(Duration::from_secs(120)));
        assert_eq!(
            super::parse_timeout("11m"),
            Err(
                "--timeout: 660s is too large to be a publication budget (at most 600s)".to_owned()
            )
        );
    }
}
