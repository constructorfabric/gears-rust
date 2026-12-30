use super::*;

fn status(error: DomainError) -> (u16, Option<Reason>) {
    let error = TaskEngineError::from(error);
    (error.status_code(), Reason::of(&error))
}

#[test]
fn every_error_has_its_status() {
    assert_eq!(
        status(DomainError::invalid("name", "is too long")),
        (400, None)
    );
    assert_eq!(
        status(DomainError::not_available(
            "parent",
            "parent and child tasks"
        )),
        (400, Some(Reason::FeatureNotAvailable))
    );
    assert_eq!(status(DomainError::IdempotencyKeyRequired).0, 428);
    assert_eq!(
        status(DomainError::PayloadTooLarge {
            field: "input",
            size: 2,
            limit: 1,
        })
        .0,
        413
    );
    assert_eq!(status(DomainError::TaskNotFound(Uuid::nil())).0, 404);
    assert_eq!(status(DomainError::QueueNotFound("q".to_owned())).0, 404);
    assert_eq!(status(DomainError::Denied).0, 403);
    assert_eq!(
        status(DomainError::DepthLimit {
            dimension: DepthDimension::QueueTenant,
            retry_after_secs: 5
        }),
        (429, Some(Reason::QueueDepthLimit))
    );
    assert_eq!(
        status(DomainError::ConcurrencyLimit {
            retry_after_secs: 1
        }),
        (429, Some(Reason::ConcurrencyLimit))
    );
    assert_eq!(
        status(DomainError::LeaseLost),
        (409, Some(Reason::LeaseLost))
    );
    assert_eq!(
        status(DomainError::ClaimRevoked),
        (403, Some(Reason::ClaimRevoked))
    );
    assert_eq!(
        status(DomainError::ConcurrentModification),
        (409, Some(Reason::ConcurrentModification))
    );
    assert_eq!(
        status(DomainError::InvalidState("x".to_owned())),
        (400, Some(Reason::InvalidState))
    );
    assert_eq!(status(DomainError::SessionNotFound(Uuid::nil())).0, 404);
    assert_eq!(status(DomainError::Unavailable("x".to_owned())).0, 503);
    // Nothing was changed and the same request may go through next time.
    assert_eq!(status(DomainError::Contention).0, 503);
    assert_eq!(
        status(DomainError::Internal("secret detail".to_owned())).0,
        500
    );
}

#[test]
fn an_internal_error_does_not_leak_its_detail() {
    let error = TaskEngineError::from(DomainError::Internal("password=hunter2".to_owned()));
    assert!(!format!("{error:?}").contains("hunter2"));
}

#[test]
fn a_decision_point_outage_is_not_a_refusal() {
    assert_eq!(DomainError::from(AuthzError::Denied), DomainError::Denied);
    assert!(matches!(
        DomainError::from(AuthzError::Unavailable),
        DomainError::Unavailable(_)
    ));
}
