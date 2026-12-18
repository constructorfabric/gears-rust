use event_broker_sdk::EventBrokerError;
use toolkit_canonical_errors::{CanonicalError, Problem};
use toolkit_gts::gts_id;

use super::{BrokerFailure, Category, CliError, ExitCode};
use crate::context::ResolveError;
use crate::produce::event_input::InputError;
use crate::signals::Signal;
use crate::signin::{SignInError, TokenSource};

/// The topic id the broker reports for the demo topic.
const DEMO_TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~cf.core.demo.topic.v1");

/// Decodes a problem body the way the SDK reads a broker answer.
fn canonical(problem: &str) -> CanonicalError {
    let Ok(problem) = serde_json::from_str::<Problem>(problem) else {
        panic!("not a problem body: {problem}");
    };
    let Ok(canonical) = CanonicalError::try_from(problem) else {
        panic!("not a canonical problem");
    };
    canonical
}

#[test]
fn each_canonical_category_has_its_exit_code() {
    let rows = [
        (
            r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.cancelled.v1~","detail":"d","context":{}}"#,
            "cancelled",
            1,
        ),
        (
            r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.unknown.v1~","detail":"d","context":{}}"#,
            "unknown",
            1,
        ),
        (
            r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~","detail":"d","context":{"constraint":"c"}}"#,
            "invalid_argument",
            7,
        ),
        (
            r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.deadline_exceeded.v1~","detail":"d","context":{}}"#,
            "deadline_exceeded",
            8,
        ),
        (
            r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~","detail":"d","context":{}}"#,
            "not_found",
            5,
        ),
        (
            r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.already_exists.v1~","detail":"d","context":{}}"#,
            "already_exists",
            6,
        ),
        (
            r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~","detail":"d","context":{"reason":"r"}}"#,
            "permission_denied",
            4,
        ),
        (
            r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.resource_exhausted.v1~","detail":"d","context":{"violations":[{"subject":"s","description":"d"}]}}"#,
            "resource_exhausted",
            8,
        ),
        (
            r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.failed_precondition.v1~","detail":"d","context":{"violations":[{"type":"t","subject":"s","description":"d"}]}}"#,
            "failed_precondition",
            6,
        ),
        (
            r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.aborted.v1~","detail":"d","context":{"reason":"r"}}"#,
            "aborted",
            6,
        ),
        (
            r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.out_of_range.v1~","detail":"d","context":{"field_violations":[{"field":"f","description":"d","reason":"r"}]}}"#,
            "out_of_range",
            7,
        ),
        (
            r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.unimplemented.v1~","detail":"d","context":{}}"#,
            "unimplemented",
            9,
        ),
        (
            r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.internal.v1~","detail":"d","context":{}}"#,
            "internal",
            1,
        ),
        (
            r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.service_unavailable.v1~","detail":"d","context":{}}"#,
            "service_unavailable",
            8,
        ),
        (
            r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.data_loss.v1~","detail":"d","context":{}}"#,
            "data_loss",
            1,
        ),
        (
            r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~","detail":"d","context":{}}"#,
            "unauthenticated",
            3,
        ),
    ];

    for (problem, name, code) in rows {
        let category = Category::from(&canonical(problem));

        assert_eq!(
            (category.name(), category.exit_code().code()),
            (name, code),
            "problem {problem}"
        );
    }
}

#[test]
fn the_json_error_object_carries_the_broker_refusal() {
    let failure = BrokerFailure::from(EventBrokerError::TopicNotFound {
        topic: DEMO_TOPIC.to_owned(),
        detail: "no topic answers".to_owned(),
    });

    assert_eq!(
        CliError::Broker(failure).error_object(),
        concat!(
            r#"{"error":{"category":"not_found","status":404,"code":null,"#,
            r#""detail":"no topic answers","resource_type":"gts.cf.core.events.topic.v1~","#,
            r#""resource_name":"gts.cf.core.events.topic.v1~cf.core.demo.topic.v1"}}"#
        )
    );
}

#[test]
fn the_json_error_object_carries_a_local_refusal() {
    let usage = CliError::Resolve(ResolveError::NoBroker);
    let credential = CliError::Resolve(ResolveError::Credential(SignInError::NoCredential {
        origin: TokenSource::Env("EVENTCTL_TOKEN".to_owned()),
    }));

    assert_eq!(
        usage.error_object(),
        concat!(
            r#"{"error":{"category":"usage","status":null,"code":null,"detail":"no broker: "#,
            r#"pass --broker, set EVENTCTL_BROKER or select a context with a broker","#,
            r#""resource_type":null,"resource_name":null}}"#
        )
    );
    assert_eq!(
        credential.error_object(),
        concat!(
            r#"{"error":{"category":"unauthenticated","status":null,"code":null,"#,
            r#""detail":"no credential: EVENTCTL_TOKEN is empty or not set","#,
            r#""resource_type":null,"resource_name":null}}"#
        )
    );
}

#[test]
fn each_handled_signal_has_its_exit_code() {
    let rows = [
        (Signal::Interrupt, 130),
        (Signal::Terminate, 143),
        (Signal::Hangup, 129),
    ];

    let codes = rows.map(|(signal, _)| (signal, ExitCode::signal(signal).code()));

    assert_eq!(codes, rows);
}

#[test]
fn an_input_refusal_exits_7_and_names_invalid_argument() {
    let error = CliError::Input(InputError::ReadOnly {
        member: "partition",
    });

    assert_eq!(error.exit_code(), ExitCode::INVALID);
    assert_eq!(
        error.error_object(),
        concat!(
            r#"{"error":{"category":"invalid_argument","status":null,"code":null,"#,
            r#""detail":"`partition` is filled by the broker on publish; remove it from the body","#,
            r#""resource_type":null,"resource_name":null}}"#
        )
    );
}

#[test]
fn a_usage_refusal_of_the_produce_flags_names_usage() {
    let error = CliError::Usage("no event: pass --data with an inline body or @FILE".to_owned());

    assert_eq!(error.exit_code(), ExitCode::USAGE);
    assert_eq!(
        error.error_object(),
        concat!(
            r#"{"error":{"category":"usage","status":null,"code":null,"#,
            r#""detail":"no event: pass --data with an inline body or @FILE","#,
            r#""resource_type":null,"resource_name":null}}"#
        )
    );
}
