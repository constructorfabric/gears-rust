//! The `eventctl` binary: parse, run, report, exit.

use clap::Parser;
use event_broker_cli::cli::Cli;
use event_broker_cli::context::{Environment, StdoutKind};
use event_broker_cli::exit::{ExitCode, StderrLine, StdoutWriteError};
use event_broker_cli::output::OutputFormat;
use event_broker_cli::signals::Signals;

/// Always ends through `std::process::exit` with the run's exit code; the
/// command flushes its own stdout before it returns.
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
        // A ready signal wins. Dropping the command is safe: a read command
        // holds no server state.
        tokio::select! {
            biased;
            signal = signals.recv() => ExitCode::signal(signal),
            result = cli.run(env) => match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    if !error.is_closed_stdout() {
                        if json_errors {
                            StderrLine::bare(&error.error_object()).write();
                        } else {
                            StderrLine::new(&error).write();
                        }
                    }
                    error.exit_code()
                }
            },
        }
    });
    std::process::exit(code.code());
}
