//! The expense-reports example's reports service: the `reports` gear, out of
//! process, in the role its configuration names. The default build embeds the
//! OIDC resolver. Without `oidc-authn`, both roles use a remote `AuthN` resolver.
//! The example's policy process is the remote PDP.
//!
//! The gears it runs are linked in `registered_gears.rs`; what they do is
//! configured in `examples/event-broker-expense-reports/deploy/compose/config/service.yaml`
//! (the api role) or `service-worker.yaml` (the worker role). `run` registers
//! the instance in the Directory as `reports`; everything else (the listener
//! and its probes, registration, publication, shutdown) is
//! `toolkit::bootstrap::oop::run_oop_with_options`. `check` loads the
//! configuration and exits. `publish-gts --registry <url>`, a deployment step,
//! publishes the documents of every linked gear, the example's contract among
//! them, to that registry with the `oop_http.internal_auth` credential and
//! exits without running a gear (`toolkit::bootstrap::run_publish_gts`).
//! `migrate`, a deployment step, applies the reports gear's migrations to the
//! database its configuration names and exits, starting no gear and calling no
//! process but that database (`toolkit::bootstrap::run_migrate`).

mod registered_gears;

use std::path::PathBuf;

use clap::{Parser, Subcommand};
use toolkit::bootstrap::oop::{OopRunOptions, oop_publication_config, run_oop_with_options};
use toolkit::bootstrap::{AppConfig, PublishGtsOptions, run_migrate, run_publish_gts};

#[derive(Parser)]
#[command(name = "reports-oop")]
#[command(about = "Expense-reports example - the reports service")]
#[command(version = env!("CARGO_PKG_VERSION"))]
struct Cli {
    /// Path to configuration file
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Log verbosity level (-v debug, -vv trace)
    #[arg(short, long, action = clap::ArgAction::Count)]
    verbose: u8,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the server
    Run,
    /// Load the configuration, then exit
    Check,
    /// Publish the GTS documents of every linked gear the configuration enables to a
    /// remote types-registry and exit (a deployment step; runs no gear)
    PublishGts {
        /// Base URI of the remote types-registry
        #[arg(long)]
        registry: String,
        /// Overall timeout, such as `30s`, `2m` or `10m` (at most 10m); a nonzero exit when it
        /// passes
        #[arg(long, default_value = "2m", value_parser = parse_timeout)]
        timeout: std::time::Duration,
    },
    /// Run the reports database's migrations and exit (a deployment step)
    Migrate,
}

/// `publish-gts --timeout`: the `gts_publication.timeout` format, held to the shared maximum.
fn parse_timeout(text: &str) -> Result<std::time::Duration, String> {
    toolkit::gts_publication::parse_publication_budget("--timeout", text)
        .map_err(|e| format!("{e:#}"))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let options = OopRunOptions {
        // The Directory name the instance registers under, which is also the
        // `gears.<name>` key the bootstrap reads.
        gear_name: "reports".to_owned(),
        config_path: cli.config,
        verbose: cli.verbose,
        version: Some(env!("CARGO_PKG_VERSION").to_owned()),
        ..OopRunOptions::default()
    };

    match cli.command {
        None | Some(Commands::Run) => {
            run_oop_with_options(options).await?;
        }
        Some(Commands::Check) => {
            AppConfig::load_or_default(options.config_path.as_ref())?;
        }
        Some(Commands::PublishGts { registry, timeout }) => {
            run_publish_gts(
                oop_publication_config(&options)?,
                PublishGtsOptions {
                    registry_endpoint: registry,
                    deadline: timeout,
                },
            )
            .await?;
        }
        Some(Commands::Migrate) => {
            run_migrate(oop_publication_config(&options)?).await?;
        }
    }
    Ok(())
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
