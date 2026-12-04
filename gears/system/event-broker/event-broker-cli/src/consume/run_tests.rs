//! The journal key a `consume` run records its group under, the buffering the
//! run phase sets, and the rule a CLI end keeps over a failure that raced it.

use std::collections::HashMap;

use event_broker_sdk::{ConsumerBuffering, EventBrokerError};
use tempfile::TempDir;

use super::RunOutcome;
use super::consumer_buffering;
use super::journal_key;
use super::reconcile;
use crate::consume::CauseContext;
use crate::context::{ContextResolver, Environment, Flags, ResolvedContext, StdoutKind};
use crate::exit::ExitCode;
use crate::signals::Signal;

const SUBJECT: &str = "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa";
const TENANT: &str = "00000000-0000-0000-0000-000000000002";
const BROKER: &str = "http://127.0.0.1:8080";

/// The context `chosen` of a config file, resolved from the environment.
fn resolved_with_context() -> ResolvedContext {
    let file = TempDir::new().expect("the temp dir is created");
    let config = file.path().join("config.yaml");
    std::fs::write(
        &config,
        "current-context: chosen\n\
         contexts:\n\
         \x20 chosen:\n\
         \x20   broker: http://chosen.example:8080\n\
         \x20   auth:\n\
         \x20     kind: static-bearer\n\
         \x20     token-env: CHOSEN_TOKEN\n\
         \x20   identity:\n\
         \x20     subject: 33333333-3333-3333-3333-333333333333\n\
         \x20     tenant: 44444444-4444-4444-4444-444444444444\n",
    )
    .expect("the config file is written");
    let vars: HashMap<String, String> = [
        ("EVENTCTL_CONFIG", config.display().to_string().as_str()),
        ("EVENTCTL_BROKER", BROKER),
        ("CHOSEN_TOKEN", "token"),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .collect();
    ContextResolver::new(Environment::from_vars(vars, StdoutKind::Pipe))
        .resolve(&Flags::default())
        .expect("the settings resolve")
}

#[test]
fn the_journal_key_is_the_context_name_or_the_broker_and_subject() {
    let context = resolved_with_context();
    assert_eq!(journal_key(&context), "chosen");

    let vars: HashMap<String, String> = [
        ("EVENTCTL_BROKER", BROKER),
        ("EVENTCTL_TOKEN", "token"),
        ("EVENTCTL_IDENTITY_SUBJECT", SUBJECT),
        ("EVENTCTL_IDENTITY_TENANT", TENANT),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .collect();
    let no_context = ContextResolver::new(Environment::from_vars(vars, StdoutKind::Pipe))
        .resolve(&Flags::default())
        .expect("the settings resolve");
    assert_eq!(
        journal_key(&no_context),
        "--broker http://127.0.0.1:8080/ aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"
    );
}

#[test]
fn the_consumer_buffers_64_events_per_partition() {
    assert_eq!(
        consumer_buffering(),
        ConsumerBuffering {
            partition_capacity: 64,
            high_watermark: 51,
            low_watermark: 32,
        }
    );
}

/// The raced failure's canonical detail is the category's own text: the body's
/// detail does not survive the read-back, so the warn is the same whatever the
/// broker sent.
#[test]
fn a_cli_end_that_cancels_wins_over_a_failure_that_raced_it() {
    let refused = RunOutcome::Finished(Err(EventBrokerError::Unauthorized {
        detail: "the broker refused the token".to_owned(),
    }));
    let cause = CauseContext {
        token_expired: false,
        client_credentials: false,
    };

    let (code, warn) = reconcile(&super::ConsumeEnd::Count, &refused, cause);
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(
        warn.as_deref(),
        Some("permission_denied (403): You do not have permission to perform this operation")
    );

    let (code, warn) = reconcile(
        &super::ConsumeEnd::Signal(Signal::Interrupt),
        &refused,
        cause,
    );
    assert_eq!(code, ExitCode::signal(Signal::Interrupt));
    assert_eq!(
        warn.as_deref(),
        Some("permission_denied (403): You do not have permission to perform this operation")
    );

    let (code, warn) = reconcile(
        &super::ConsumeEnd::Count,
        &RunOutcome::Finished(Ok(())),
        cause,
    );
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(warn, None);

    let (code, warn) = reconcile(&super::ConsumeEnd::Count, &RunOutcome::Panicked, cause);
    assert_eq!(code, ExitCode::SUCCESS);
    assert_eq!(warn, None);
}
