#![allow(clippy::expect_used, clippy::unwrap_used)]

use serde_json::json;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::{AuditActor, CREATE, GroupAuditEvent, UPDATE, is_own_reason};
use crate::domain::error::{DomainError, UnsupportedResource};
use crate::test_support::event_lines::{contains_all, only_event_line};

const CALLER: Uuid = Uuid::from_u128(0xCAFE);
const HOME: Uuid = Uuid::from_u128(0x40);
const TENANT: Uuid = Uuid::from_u128(0xA);
const GROUP: Uuid = Uuid::from_u128(0x1);

fn ctx(subject_type: Option<&str>) -> SecurityContext {
    let builder = SecurityContext::builder()
        .subject_id(CALLER)
        .subject_tenant_id(HOME);
    match subject_type {
        Some(subject_type) => builder.subject_type(subject_type),
        None => builder,
    }
    .build()
    .expect("ctx")
}

#[test]
fn an_event_keeps_the_actor_apart_from_the_target_tenant() {
    let event = GroupAuditEvent::new(&ctx(Some("user")), CREATE, TENANT, Some(GROUP));

    assert_eq!(
        event.actor,
        Some(AuditActor {
            subject_id: CALLER,
            subject_type: Some("user".to_owned()),
            subject_tenant_id: HOME,
        })
    );
    assert_eq!(event.tenant_id, TENANT);
    assert_eq!(event.group_id, Some(GROUP));
    assert_eq!(event.user_id, None);
    assert_eq!((event.operation, event.outcome), (CREATE, "ok"));
    assert_eq!(event.reason, None);
}

#[test]
fn an_unknown_actor_type_stays_unknown() {
    let event = GroupAuditEvent::new(&ctx(None), CREATE, TENANT, Some(GROUP));
    assert_eq!(event.actor.expect("a caller").subject_type, None);
}

/// The request is over when the group goes, so nothing comes from the task that
/// makes the event.
#[tokio::test]
async fn the_event_of_a_deleted_group_names_the_request_that_asked_for_it() {
    let caller = AuditActor::from(&ctx(Some("user")));
    let event = toolkit::api::with_request_id(Some("another".to_owned()), async {
        let asked_in = Some("req-42".to_owned());
        GroupAuditEvent::group_deleted(caller.clone(), TENANT, GROUP, asked_in)
    })
    .await;

    assert_eq!(
        (event.operation, event.outcome),
        ("user_group_delete", "ok")
    );
    assert_eq!(event.actor, Some(caller));
    assert_eq!(event.correlation_id.as_deref(), Some("req-42"));
    assert_eq!((event.tenant_id, event.group_id), (TENANT, Some(GROUP)));
    assert_eq!((event.user_id, event.reason), (None, None));
}

/// The format of the stored events. Two versions of AM can share the outbox,
/// so it may only grow.
#[test]
fn an_event_is_stored_in_a_fixed_format() {
    let event = GroupAuditEvent::new(&ctx(Some("user")), CREATE, TENANT, Some(GROUP));
    let refused = GroupAuditEvent {
        actor: None,
        ..event.clone().denied("GUARD_REFUSED".to_owned())
    };
    let stored = |outcome: &str, reason: Option<&str>, actor: serde_json::Value| {
        json!({
            "event_id": event.event_id,
            "operation": "user_group_create",
            "outcome": outcome,
            "reason": reason,
            "actor": actor,
            "tenant_id": TENANT,
            "group_id": GROUP,
            "user_id": null,
            "correlation_id": null,
        })
    };

    let actor = json!({
        "subject_id": CALLER,
        "subject_type": "user",
        "subject_tenant_id": HOME,
    });
    assert_eq!(
        serde_json::to_value(&event).expect("JSON"),
        stored("ok", None, actor)
    );
    assert_eq!(
        serde_json::to_value(&refused).expect("JSON"),
        stored("denied", Some("GUARD_REFUSED"), json!(null))
    );
}

#[test]
fn two_events_have_two_ids() {
    let event = || GroupAuditEvent::new(&ctx(None), CREATE, TENANT, Some(GROUP)).event_id;
    assert_ne!(event(), event());
}

#[tokio::test]
async fn an_event_carries_the_id_of_the_request_it_belongs_to() {
    let event = || async { GroupAuditEvent::new(&ctx(None), UPDATE, TENANT, Some(GROUP)) };

    let inside = toolkit::api::with_request_id(Some("req-42".to_owned()), event()).await;
    let outside = event().await;

    assert_eq!(inside.correlation_id.as_deref(), Some("req-42"));
    assert_eq!(outside.correlation_id, None);
}

#[tracing_test::traced_test]
#[tokio::test]
async fn a_line_carries_every_field_of_the_event() {
    let event = toolkit::api::with_request_id(Some("req-42".to_owned()), async {
        GroupAuditEvent::new(&ctx(Some("user")), CREATE, TENANT, Some(GROUP))
    })
    .await;

    event.log();

    logs_assert(|lines| {
        contains_all(
            only_event_line(lines)?,
            [
                format!("event=\"{CREATE}\""),
                format!("event_id={}", event.event_id),
                "outcome=\"ok\"".to_owned(),
                format!("subject_id={CALLER}"),
                "subject_type=\"user\"".to_owned(),
                format!("subject_tenant_id={HOME}"),
                format!(" tenant_id={TENANT}"),
                format!("group_id={GROUP}"),
                "correlation_id=\"req-42\"".to_owned(),
            ],
        )
    });
    // Nothing is made up for a field without a value.
    for absent in ["reason", "user_id", "actor="] {
        assert!(!logs_contain(absent), "{absent}");
    }
}

#[tracing_test::traced_test]
#[test]
fn a_line_without_a_caller_names_the_system() {
    let event = GroupAuditEvent {
        actor: None,
        ..GroupAuditEvent::new(&ctx(Some("user")), CREATE, TENANT, Some(GROUP))
    };

    event.denied("GUARD_REFUSED".to_owned()).log();

    logs_assert(|lines| {
        contains_all(
            only_event_line(lines)?,
            [
                "actor=\"system\"".to_owned(),
                "outcome=\"denied\"".to_owned(),
                "reason=\"GUARD_REFUSED\"".to_owned(),
                format!(" tenant_id={TENANT}"),
                format!("group_id={GROUP}"),
            ],
        )
    });
    assert!(!logs_contain("subject_"));
}

#[test]
fn a_refusal_has_an_outcome_and_a_stable_reason() {
    let detail = || "Night shift".to_owned();
    let resource = detail;
    for (err, outcome, reason) in [
        (
            DomainError::CrossTenantDenied { cause: None },
            "denied",
            "CROSS_TENANT_DENIED",
        ),
        (
            DomainError::NotFound {
                detail: detail(),
                resource: resource(),
            },
            "denied",
            "TENANT_NOT_FOUND",
        ),
        (
            DomainError::UserGroupNotFound {
                detail: detail(),
                resource: resource(),
            },
            "denied",
            "USER_GROUP_NOT_FOUND",
        ),
        (
            DomainError::Validation { detail: detail() },
            "denied",
            "VALIDATION",
        ),
        (
            DomainError::UserGroupPreconditionFailed { detail: detail() },
            "denied",
            "PRECONDITION_FAILED",
        ),
        (
            DomainError::UserGroupPreconditionRequired { detail: detail() },
            "denied",
            "PRECONDITION_REQUIRED",
        ),
        (
            DomainError::UserGroupConflict {
                reason: "GROUP_NAME_TAKEN",
                detail: detail(),
            },
            "denied",
            "GROUP_NAME_TAKEN",
        ),
        (
            DomainError::UserGroupGrantRefused {
                reason: "ROLE_NOT_ASSIGNABLE".to_owned(),
                detail: detail(),
            },
            "denied",
            "ROLE_NOT_ASSIGNABLE",
        ),
        (
            DomainError::UserGroupsDisabled,
            "denied",
            "USER_GROUPS_DISABLED",
        ),
        (
            DomainError::UserGroupConflict {
                reason: "USER_GROUP_HAS_ASSIGNMENTS",
                detail: detail(),
            },
            "denied",
            "USER_GROUP_HAS_ASSIGNMENTS",
        ),
        (
            DomainError::UserGroupConflict {
                reason: "USER_DELETION_PENDING",
                detail: detail(),
            },
            "denied",
            "USER_DELETION_PENDING",
        ),
        // Nobody refused anything. The checks were out of date.
        (
            DomainError::UserGroupConflict {
                reason: "GROUP_CHANGED",
                detail: detail(),
            },
            "failed",
            "GROUP_CHANGED",
        ),
        (
            DomainError::UserNotFound {
                detail: detail(),
                resource: resource(),
            },
            "denied",
            "USER_NOT_FOUND",
        ),
        (
            DomainError::UserGroupMembershipQuotaExceeded { max: 200 },
            "denied",
            "MEMBERSHIP_QUOTA_EXCEEDED",
        ),
        (
            DomainError::RegistryRefusedCaller(
                CanonicalError::unauthenticated()
                    .with_reason("EXPIRED")
                    .create(),
            ),
            "denied",
            "REGISTRY_REFUSED_CALLER",
        ),
        (
            DomainError::IdpUnavailable { detail: detail() },
            "failed",
            "IDP_UNAVAILABLE",
        ),
        (
            DomainError::UnsupportedOperation {
                detail: detail(),
                resource: UnsupportedResource::User,
            },
            "failed",
            "UNSUPPORTED_OPERATION",
        ),
        (
            DomainError::Aborted {
                reason: detail(),
                detail: detail(),
            },
            "failed",
            "SERIALIZATION_CONFLICT",
        ),
        (
            DomainError::ServiceUnavailable {
                detail: detail(),
                retry_after: None,
                cause: None,
            },
            "failed",
            "SERVICE_UNAVAILABLE",
        ),
        (DomainError::internal(detail()), "failed", "INTERNAL"),
        // Not an error of user groups, so nothing is said about it.
        (
            DomainError::FeatureDisabled { detail: detail() },
            "failed",
            "INTERNAL",
        ),
    ] {
        let event = GroupAuditEvent::new(&ctx(None), UPDATE, TENANT, Some(GROUP)).refused(&err);

        assert_eq!(
            (event.outcome, event.reason.as_deref()),
            (outcome, Some(reason))
        );
        assert!(!format!("{event:?}").contains("Night shift"));
        // Only the grant authority gives a reason of its own. It cannot give
        // one of the others.
        let of_authority = matches!(err, DomainError::UserGroupGrantRefused { .. });
        assert_eq!(is_own_reason(reason), !of_authority, "{reason}");
    }
}
