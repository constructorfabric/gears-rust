//! The run-end table: each end's exit code and stderr line.

use event_broker_sdk::EventBrokerError;
use toolkit_canonical_errors::{CanonicalError, Problem};
use toolkit_gts::gts_id;

use super::{CauseContext, ConsumeEnd};
use crate::exit::CliError;
use crate::signals::Signal;

/// The event type id a not-found cause names.
const TYPE_ID: &str = gts_id!("gts.cf.core.events.event.v1~example.reports.report.requested.v1~");

/// A run whose token is neither expired nor renewed: a static bearer read
/// from the settings.
const STATIC: CauseContext = CauseContext {
    token_expired: false,
    client_credentials: false,
};

/// A run whose token is past its `expires_at`.
const EXPIRED: CauseContext = CauseContext {
    token_expired: true,
    client_credentials: false,
};

/// A run whose credential renews by itself.
const CLIENT: CauseContext = CauseContext {
    token_expired: false,
    client_credentials: true,
};

/// The problem body of an `out_of_range` refusal, decoded the way the SDK
/// reads a broker answer.
const OUT_OF_RANGE: &str = concat!(
    r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.out_of_range.v1~","#,
    r#""detail":"the seek offset is outside the admissible range","#,
    r#""context":{"field_violations":[{"field":"f","description":"d","reason":"r"}]}}"#
);

/// A run the SDK ended with `error`, read with `cause`.
fn ended(error: EventBrokerError, cause: CauseContext) -> ConsumeEnd {
    ConsumeEnd::RunEnded {
        result: Ok(Err(error)),
        cause,
    }
}

/// The exhausted run the re-JOIN budget leaves, `last_error` its cause.
fn exhausted(last_error: Option<EventBrokerError>) -> EventBrokerError {
    EventBrokerError::SubscriptionRecoveryExhausted {
        attempts: 17,
        detail: "max re-JOIN attempts exceeded".to_owned(),
        last_error: last_error.map(Box::new),
    }
}

/// The 401 a REST JOIN reads back: a canonical `Unauthenticated` in the
/// `Other` form the SDK's error inversion leaves it in.
fn unauthenticated() -> EventBrokerError {
    EventBrokerError::Other {
        canonical: CanonicalError::unauthenticated()
            .with_reason("AUTHN_FAILED".to_owned())
            .create(),
    }
}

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
fn a_consume_end_maps_to_its_exit_code_and_line() {
    assert_eq!(
        ConsumeEnd::Signal(Signal::Interrupt).exit_code().code(),
        130
    );
    assert_eq!(
        ConsumeEnd::Signal(Signal::Terminate).exit_code().code(),
        143
    );
    assert_eq!(ConsumeEnd::Signal(Signal::Hangup).line(), None);

    let idle = ConsumeEnd::Idle {
        printed: 0,
        requested: Some(1),
    };
    assert_eq!(idle.exit_code().code(), 10);
    assert_eq!(
        idle.line().as_deref(),
        Some("--idle-timeout reached after 0 of 1 events")
    );

    let quiet = ConsumeEnd::Idle {
        printed: 0,
        requested: None,
    };
    assert_eq!(quiet.exit_code().code(), 0);
    assert_eq!(quiet.line(), None);

    let failed = ConsumeEnd::PrepareFailed(CliError::Usage("no broker".to_owned()));
    assert_eq!(failed.exit_code().code(), 2);
    assert_eq!(failed.line(), None);

    let counted = ConsumeEnd::Count;
    assert_eq!(counted.exit_code().code(), 0);
    assert_eq!(counted.line(), None);
}

/// The run's own end: a success without a cancel cannot happen, a panicked
/// task is a failure, and a refusal maps by its category.
#[tokio::test]
async fn a_runended_run_maps_by_its_category() {
    assert_eq!(
        ConsumeEnd::RunEnded {
            result: Ok(Ok(())),
            cause: STATIC,
        }
        .exit_code()
        .code(),
        1
    );

    let aborted = tokio::spawn(async {});
    aborted.abort();
    let joined = aborted.await;
    assert!(joined.is_err(), "the aborted task yields a join error");
    assert_eq!(
        ConsumeEnd::RunEnded {
            result: joined.map(Ok),
            cause: STATIC,
        }
        .exit_code()
        .code(),
        1
    );

    let forbidden = ended(
        EventBrokerError::Unauthorized {
            detail: "not authorized".to_owned(),
        },
        STATIC,
    );
    assert_eq!(forbidden.exit_code().code(), 4);

    let refused = ended(
        EventBrokerError::Other {
            canonical: canonical(
                r#"{"type":"gts://gts.cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~","detail":"Authentication required","context":{}}"#,
            ),
        },
        STATIC,
    );
    assert_eq!(refused.exit_code().code(), 3);
}

#[test]
fn a_closed_stdout_maps_by_its_kind() {
    let pipe = ConsumeEnd::OutputClosed(std::io::ErrorKind::BrokenPipe);
    assert_eq!(pipe.exit_code().code(), 0);
    assert_eq!(pipe.line(), None);

    let failed = ConsumeEnd::OutputClosed(std::io::ErrorKind::Other);
    assert_eq!(failed.exit_code().code(), 1);
}

#[test]
fn an_exhausted_401_exits_3_with_the_revoked_text() {
    let end = ended(exhausted(Some(unauthenticated())), STATIC);

    assert_eq!(end.exit_code().code(), 3);
    assert_eq!(
        end.line().as_deref(),
        Some("the broker refused the token (revoked?)")
    );
}

/// Both shapes the failure renders carry the same authored sentence: the
/// plain line and the JSON object's `detail` (`with_detail` replaces both).
#[test]
fn a_refused_token_names_the_revoked_sentence_in_both_shapes() {
    let end = ended(exhausted(Some(unauthenticated())), STATIC);

    assert_eq!(end.exit_code().code(), 3);
    assert_eq!(
        end.line().as_deref(),
        Some("the broker refused the token (revoked?)")
    );
    let Some(error) = end.error() else {
        panic!("a run-phase failure leaves an error to report");
    };
    assert_eq!(
        error.error_object(),
        concat!(
            r#"{"error":{"category":"unauthenticated","status":401,"code":null,"#,
            r#""detail":"the broker refused the token (revoked?)","resource_type":null,"#,
            r#""resource_name":null}}"#
        )
    );
}

#[test]
fn a_password_token_past_its_expiry_names_the_renewal_limit() {
    let end = ended(exhausted(Some(unauthenticated())), EXPIRED);

    assert_eq!(end.exit_code().code(), 3);
    assert_eq!(
        end.line().as_deref(),
        Some(
            "the access token expired during consume; password sign-in cannot renew a running \
             consume until #6171; use a client-credentials context or a longer token lifetime"
        )
    );
}

/// Both shapes the failure renders carry the same authored sentence: the
/// plain line and the JSON object's `detail` (`with_detail` replaces both).
#[test]
fn an_expired_token_names_the_renewal_limit_in_both_shapes() {
    let end = ended(exhausted(Some(unauthenticated())), EXPIRED);

    assert_eq!(end.exit_code().code(), 3);
    assert_eq!(
        end.line().as_deref(),
        Some(
            "the access token expired during consume; password sign-in cannot renew a running \
             consume until #6171; use a client-credentials context or a longer token lifetime"
        )
    );
    let Some(error) = end.error() else {
        panic!("a run-phase failure leaves an error to report");
    };
    assert_eq!(
        error.error_object(),
        concat!(
            r#"{"error":{"category":"unauthenticated","status":401,"code":null,"#,
            r#""detail":"the access token expired during consume; password sign-in cannot renew"#,
            r#" a running consume until #6171; use a client-credentials context or a longer"#,
            r#" token lifetime","resource_type":null,"resource_name":null}}"#
        )
    );
}

#[test]
fn an_unauthorized_cause_exits_4() {
    let end = ended(
        EventBrokerError::Unauthorized {
            detail: "not authorized".to_owned(),
        },
        STATIC,
    );

    assert_eq!(end.exit_code().code(), 4);
    assert_eq!(
        end.line().as_deref(),
        Some("permission_denied (403): You do not have permission to perform this operation")
    );
}

#[test]
fn a_refused_seek_with_an_invalid_argument_category_exits_7() {
    let refused = EventBrokerError::InvalidInitialPosition {
        violations: Vec::new(),
        detail: "the seek position is below the topic's retention floor".to_owned(),
    };
    let end = ended(exhausted(Some(refused)), STATIC);

    assert_eq!(end.exit_code().code(), 7);
    assert_eq!(
        end.line().as_deref(),
        Some("invalid_argument (400): the seek position is below the topic's retention floor")
    );
}

#[test]
fn a_refused_seek_with_an_out_of_range_category_exits_7() {
    let refused = EventBrokerError::Other {
        canonical: canonical(OUT_OF_RANGE),
    };
    let end = ended(exhausted(Some(refused)), STATIC);

    assert_eq!(end.exit_code().code(), 7);
    assert_eq!(
        end.line().as_deref(),
        Some("out_of_range (400): the seek offset is outside the admissible range")
    );
}

#[test]
fn a_transport_cause_exits_8_and_names_the_broker() {
    let bare = ended(EventBrokerError::Transport("no answer".to_owned()), STATIC);
    assert_eq!(bare.exit_code().code(), 8);
    assert_eq!(
        bare.line().as_deref(),
        Some("the broker could not be reached")
    );

    let spent = ended(
        exhausted(Some(EventBrokerError::Transport("no answer".to_owned()))),
        STATIC,
    );
    assert_eq!(spent.exit_code().code(), 8);
    assert_eq!(
        spent.line().as_deref(),
        Some("the broker could not be reached")
    );
}

/// Both shapes the failure renders carry the same authored sentence: the
/// plain line and the JSON object's `detail` (`with_detail` replaces both).
/// A transport failure carries no wire status, so the object's `status` is
/// null and its category names the exit-code family.
#[test]
fn a_transport_failure_names_the_broker_in_both_shapes() {
    let end = ended(EventBrokerError::Transport("no answer".to_owned()), STATIC);

    assert_eq!(end.exit_code().code(), 8);
    assert_eq!(
        end.line().as_deref(),
        Some("the broker could not be reached")
    );
    let Some(error) = end.error() else {
        panic!("a run-phase failure leaves an error to report");
    };
    assert_eq!(
        error.error_object(),
        concat!(
            r#"{"error":{"category":"service_unavailable","status":null,"code":null,"#,
            r#""detail":"the broker could not be reached","resource_type":null,"#,
            r#""resource_name":null}}"#
        )
    );
}

#[test]
fn a_client_credentials_context_adds_the_idp_line() {
    let end = ended(EventBrokerError::Transport("no answer".to_owned()), CLIENT);

    assert_eq!(end.exit_code().code(), 8);
    assert_eq!(
        end.line().as_deref(),
        Some(
            "the broker could not be reached or the identity provider stopped issuing tokens; \
             `eventctl auth login` tells which"
        )
    );
}

/// Both shapes the failure renders carry the same authored sentence: the
/// plain line and the JSON object's `detail` (`with_detail` replaces both).
#[test]
fn a_client_credentials_transport_names_the_idp_line_in_both_shapes() {
    let end = ended(EventBrokerError::Transport("no answer".to_owned()), CLIENT);

    assert_eq!(end.exit_code().code(), 8);
    assert_eq!(
        end.line().as_deref(),
        Some(
            "the broker could not be reached or the identity provider stopped issuing tokens; \
             `eventctl auth login` tells which"
        )
    );
    let Some(error) = end.error() else {
        panic!("a run-phase failure leaves an error to report");
    };
    assert_eq!(
        error.error_object(),
        concat!(
            r#"{"error":{"category":"service_unavailable","status":null,"code":null,"#,
            r#""detail":"the broker could not be reached or the identity provider stopped"#,
            r#" issuing tokens; `eventctl auth login` tells which","resource_type":null,"#,
            r#""resource_name":null}}"#
        )
    );
}

#[test]
fn an_exhausted_run_with_no_cause_exits_8() {
    let end = ended(exhausted(None), STATIC);

    assert_eq!(end.exit_code().code(), 8);
    assert_eq!(
        end.line().as_deref(),
        Some("service_unavailable (503): Service temporarily unavailable")
    );
}

#[test]
fn any_other_cause_maps_by_its_category() {
    let unknown_type = ended(
        EventBrokerError::EventTypeUnknown {
            event_type: TYPE_ID.to_owned(),
            detail: "no such event type".to_owned(),
        },
        STATIC,
    );
    assert_eq!(unknown_type.exit_code().code(), 5);
    assert_eq!(
        unknown_type.line().as_deref(),
        Some("not_found (404): no such event type")
    );

    let unbuilt = ended(
        EventBrokerError::Unimplemented("named consumer groups".to_owned()),
        STATIC,
    );
    assert_eq!(unbuilt.exit_code().code(), 9);
    assert_eq!(
        unbuilt.line().as_deref(),
        Some("unimplemented (501): named consumer groups")
    );
}

#[test]
fn an_output_closed_run_names_the_write_failure() {
    let failed = ConsumeEnd::OutputClosed(std::io::ErrorKind::Other);

    assert_eq!(failed.exit_code().code(), 1);
    assert_eq!(
        failed.line().as_deref(),
        Some("cannot write the output: other error")
    );
}
