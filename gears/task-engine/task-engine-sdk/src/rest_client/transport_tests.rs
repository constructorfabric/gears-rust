use std::time::Duration;

use toolkit_contract::runtime::config::RetryConfig;
use toolkit_contract::runtime::http::map_http_error;
use toolkit_contract::runtime::transport_error::TransportError;

use super::{Again, delay_before, may_retry};
use crate::error::{Reason, TaskResource};

fn problem_of(error: crate::TaskEngineError) -> TransportError {
    let status = error.status_code();
    let body = serde_json::to_string(&crate::Problem::from(error)).expect("a body");
    map_http_error(status, body, None)
}

#[test]
fn a_lost_lease_is_never_sent_again() {
    for reason in [Reason::LeaseLost, Reason::ClaimRevoked] {
        let error = if reason == Reason::LeaseLost {
            TaskResource::aborted("the lease is gone")
                .with_reason(reason.as_str())
                .create()
        } else {
            TaskResource::permission_denied()
                .with_reason(reason.as_str())
                .create()
        };
        let error = problem_of(error);
        assert!(!may_retry(&error, Again::Safe), "{reason}");
        assert!(!may_retry(&error, Again::OnlyWhenRefused), "{reason}");
    }
}

#[test]
fn a_shed_request_and_a_broken_network_are_sent_again() {
    let shed = problem_of(
        crate::CanonicalError::service_unavailable()
            .with_retry_after_seconds(2)
            .create(),
    );
    assert!(may_retry(&shed, Again::Safe));
    assert!(may_retry(&shed, Again::OnlyWhenRefused));

    // Without an answer nobody knows what a claim took.
    let lost = TransportError::Timeout(Duration::from_secs(1));
    assert!(may_retry(&lost, Again::Safe));
    assert!(!may_retry(&lost, Again::OnlyWhenRefused));

    for status in [400, 404, 409, 500] {
        let refused = map_http_error(status, String::new(), None);
        assert!(!may_retry(&refused, Again::Safe), "{status}");
    }
}

#[test]
fn a_claim_is_sent_again_only_when_the_answer_says_that_nothing_was_done() {
    // `429` and `503`: the request was shed before any work.
    for status in [429, 503] {
        let shed = map_http_error(status, String::new(), None);
        assert!(may_retry(&shed, Again::Safe), "{status}");
        // A `503` with no problem document is not from the engine or the
        // gateway of the platform: a proxy also sends it when the engine
        // dropped the connection after it took the request.
        assert_eq!(
            may_retry(&shed, Again::OnlyWhenRefused),
            status == 429,
            "{status}"
        );
        // As a problem document of the engine, both say it.
        let error = if status == 429 {
            TaskResource::resource_exhausted("the node is full")
                .with_quota_violation("requests", "too many")
                .create()
        } else {
            crate::CanonicalError::service_unavailable().create()
        };
        let shed = problem_of(error);
        assert!(may_retry(&shed, Again::OnlyWhenRefused), "{status} {shed}");
    }
    // `502` and `504` come from a gateway that got no answer in time. The
    // engine may have taken the tasks: a second claim would leave them
    // with no worker until their assignment times out.
    for status in [502, 504] {
        let unknown = map_http_error(status, String::new(), None);
        assert!(may_retry(&unknown, Again::Safe), "{status}");
        assert!(!may_retry(&unknown, Again::OnlyWhenRefused), "{status}");
    }
}

#[test]
fn the_engine_decides_how_long_to_wait() {
    let retry = RetryConfig {
        max_attempts: 4,
        base_delay: Duration::from_millis(100),
        max_delay: Duration::from_secs(1),
        multiplier: 2.0,
    };
    let shed = map_http_error(429, String::new(), Some(Duration::from_millis(300)));
    assert_eq!(delay_before(&retry, 1, &shed), Duration::from_millis(300));
    let slow = map_http_error(429, String::new(), Some(Duration::from_secs(60)));
    assert_eq!(delay_before(&retry, 1, &slow), Duration::from_secs(1));
    let lost = TransportError::Timeout(Duration::from_secs(1));
    assert_eq!(delay_before(&retry, 1, &lost), Duration::from_millis(100));
    assert_eq!(delay_before(&retry, 3, &lost), Duration::from_millis(400));
    assert_eq!(delay_before(&retry, 9, &lost), Duration::from_secs(1));
}
