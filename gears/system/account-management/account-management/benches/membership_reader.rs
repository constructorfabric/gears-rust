//! How long authorization waits for the groups of a user, and how that changes
//! when the number of other links grows. See `README.md` for what is measured
//! and how to read the result.
//!
//! `cargo bench -p cf-gears-account-management --features integration
//!  --bench membership_reader`

#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a program for the command line"
)]

#[macro_use]
#[path = "../tests/common/mod.rs"]
mod common;
#[path = "membership_reader/mod.rs"]
mod membership_reader;

use std::process::ExitCode;

use membership_reader::Bench;
use membership_reader::population::AM_PROFILE;
use membership_reader::report::{Report, succeeded};
use membership_reader::settings::Settings;

fn main() -> ExitCode {
    // `cargo test --all-targets` starts this program too, without the argument.
    if !std::env::args().any(|argument| argument == "--bench") {
        println!("this is a benchmark; start it with `cargo bench`");
        return ExitCode::SUCCESS;
    }
    let settings = Settings::from_variables(|name| std::env::var(name).ok());
    match settings.and_then(|settings| measure(&settings)) {
        Ok(report) if succeeded(report.verdict) => ExitCode::SUCCESS,
        Ok(_) => {
            eprintln!("this is no proof that the read stays fast; see `README.md`");
            ExitCode::FAILURE
        }
        Err(err) => {
            eprintln!("the benchmark ended without a result: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn measure(settings: &Settings) -> anyhow::Result<Report> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()?;
    let report = runtime.block_on(async {
        let bench = Bench::prepare(AM_PROFILE, &settings.links).await?;
        bench.verify().await?;
        bench.measure(settings).await
    })?;
    println!("{report}");
    if let Some(path) = std::env::var_os("BENCH_JSON") {
        std::fs::write(path, serde_json::to_vec_pretty(&report)?)?;
    }
    Ok(report)
}
