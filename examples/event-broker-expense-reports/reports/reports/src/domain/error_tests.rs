//! How a failure to publish a report request is classified.

use event_broker_sdk::EventBrokerError;
use toolkit_canonical_errors::CanonicalError;
use uuid::{Uuid, uuid};

use super::ReportsError;

/// Cara's tenant, the request's tenant.
const TENANT_B: Uuid = uuid!("b0000000-0000-4000-8000-000000000002");

/// Cara, the request's owner.
const CARA: Uuid = uuid!("11000000-0000-4000-8000-000000000003");

/// A refusal is the caller's; a transport failure means the broker cannot be
/// reached; a rate limit, as either variant, means the broker will not take
/// the publish now; a broker that refuses the api's bearer (401) and a
/// payload the broker's schema refuses are failures to publish. Every
/// classification but the refusal keeps the tenant and the owner.
#[test]
fn each_broker_failure_is_a_refusal_an_outage_a_throttle_or_not_published() {
    let unauthorized = EventBrokerError::Unauthorized {
        detail: "not authorized to produce".to_owned(),
    };
    let transport = EventBrokerError::Transport("client error (Connect)".to_owned());
    let rate_limited = EventBrokerError::RateLimited {
        retry_after_secs: 1,
        detail: "publish rate limit exceeded".to_owned(),
    };
    let rate_limit_exceeded = EventBrokerError::RateLimitExceeded {
        retry_after_secs: 1,
        detail: "publish rate limit exceeded".to_owned(),
    };
    let unauthenticated = EventBrokerError::Other {
        canonical: CanonicalError::unauthenticated()
            .with_reason("the bearer token is not valid")
            .create(),
    };
    let data_invalid = EventBrokerError::EventDataInvalid {
        event_type: "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~".to_owned(),
        errors: vec!["/travel_cents: must be at least 1".to_owned()],
        detail: "event data does not match its schema".to_owned(),
    };
    let cases = [
        (
            unauthorized.clone(),
            ReportsError::Refused {
                source: Box::new(unauthorized),
            },
        ),
        (
            transport.clone(),
            ReportsError::BrokerUnavailable {
                tenant: TENANT_B,
                owner: CARA,
                source: Box::new(transport),
            },
        ),
        (
            rate_limited.clone(),
            ReportsError::BrokerBusy {
                tenant: TENANT_B,
                owner: CARA,
                source: Box::new(rate_limited),
            },
        ),
        (
            rate_limit_exceeded.clone(),
            ReportsError::BrokerBusy {
                tenant: TENANT_B,
                owner: CARA,
                source: Box::new(rate_limit_exceeded),
            },
        ),
        (
            unauthenticated.clone(),
            ReportsError::NotPublished {
                tenant: TENANT_B,
                owner: CARA,
                source: Box::new(unauthenticated),
            },
        ),
        (
            data_invalid.clone(),
            ReportsError::NotPublished {
                tenant: TENANT_B,
                owner: CARA,
                source: Box::new(data_invalid),
            },
        ),
    ];
    // `ReportsError` has no `PartialEq` (its sources do not): the whole value
    // is compared through its derived `Debug`, every field included.
    for (failure, expected) in cases {
        let case = format!("{failure:?}");
        assert_eq!(
            (
                case.as_str(),
                format!("{:?}", ReportsError::publishing(TENANT_B, CARA, failure))
            ),
            (case.as_str(), format!("{expected:?}"))
        );
    }
}
