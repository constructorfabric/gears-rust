//! The `eventctl` binary: parse, run, report, exit.

use clap::Parser;
use event_broker_cli::cli::{Cli, Command};
use event_broker_cli::consume::{self, ConsumeEnd};
use event_broker_cli::context::{Environment, StdoutKind};
use event_broker_cli::exit::{CliError, ExitCode, StderrLine, StdoutWriteError};
use event_broker_cli::output::OutputFormat;
use event_broker_cli::produce::{self, ProduceEnd};
use event_broker_cli::signals::Signals;

/// Always ends through `std::process::exit` with the run's exit code; the
/// command flushes its own stdout before it returns. Consume and produce
/// write nothing to stdout after they return, and main never flushes it for
/// them: a stalled stdout reader must not hold the exit.
fn main() {
    let env = Environment::capture();
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => {
            // clap writes help and version to stdout and usage errors to
            // stderr, and picks the exit code (0 or 2) itself. A stdout reader
            // that went away is not a failure: the run keeps clap's code. Any
            // failed stderr write is.
            if let Err(print_error) = error.print()
                && (error.use_stderr() || !StdoutWriteError::new(print_error).is_closed_reader())
            {
                std::process::exit(ExitCode::FAILURE.code());
            }
            std::process::exit(error.exit_code());
        }
    };
    // The failure line's shape follows the effective output format, decided
    // the way a successful run decides it: `-o json` when the flag says so,
    // else the stdout default (json on a pipe, table on a terminal).
    let json_errors = match cli.global.output {
        Some(OutputFormat::Json) => true,
        Some(OutputFormat::Table) => false,
        None => env.stdout() == StdoutKind::Pipe,
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            StderrLine::new(&format_args!("cannot start the async runtime: {error}")).write();
            std::process::exit(ExitCode::FAILURE.code());
        }
    };
    let code = runtime.block_on(async {
        // Installed before the command builds a client, so a signal that
        // arrives during a request is already handled.
        let mut signals = match Signals::install() {
            Ok(signals) => signals,
            Err(error) => {
                StderrLine::new(&format_args!("cannot install the signal handlers: {error}"))
                    .write();
                return ExitCode::FAILURE;
            }
        };
        // produce and consume race their own bodies against the signal
        // stream: consume's phases and cleanup hold the group's lifecycle,
        // and produce's publish in flight must outlive the first signal, so
        // both are dispatched outside the generic race below.
        if let Command::Produce { args } = cli.command {
            return match produce::run(&cli.global, &args, env, &mut signals).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(ProduceEnd::Signalled(signal)) => ExitCode::signal(signal),
                Err(ProduceEnd::Failed(error)) => finish(&error, json_errors),
            };
        }
        if let Command::Consume { args } = cli.command {
            return match consume::run(&cli.global, &args, env, &mut signals).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(ConsumeEnd::PrepareFailed(error)) => finish(&error, json_errors),
                Err(end) => {
                    let Some(error) = end.error() else {
                        if let Some(line) = end.line() {
                            StderrLine::new(&line).write();
                        }
                        return end.exit_code();
                    };
                    finish(&error, json_errors)
                }
            };
        }
        // A ready signal wins. Dropping the command is safe: a read command
        // holds no server state.
        tokio::select! {
            biased;
            signal = signals.recv() => ExitCode::signal(signal),
            result = cli.run(env) => match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => finish(&error, json_errors),
            },
        }
    });
    std::process::exit(code.code());
}

/// Writes `error`'s stderr line while stdout's reader is still there, and
/// returns the code the run ends with.
fn finish(error: &CliError, json_errors: bool) -> ExitCode {
    if !error.is_closed_stdout() {
        if json_errors {
            StderrLine::bare(&error.error_object()).write();
        } else {
            StderrLine::new(&error).write();
        }
    }
    error.exit_code()
}
