//! Unit tests for the request-path error mapping in [`super`].

use account_management_sdk::{PrincipalLifecycleEvent, PrincipalLifecycleHookError};
use uuid::Uuid;

use super::into_domain_error;
use crate::domain::error::DomainError;

#[test]
fn request_path_maps_retryable_to_service_unavailable_and_terminal_to_internal() {
    let event = PrincipalLifecycleEvent::UserDeprovisioned {
        tenant_id: Uuid::now_v7(),
        user_id: Uuid::now_v7(),
    };

    let retryable = into_domain_error(
        &event,
        PrincipalLifecycleHookError::Retryable {
            detail: "x".to_owned(),
        },
    );
    assert!(
        matches!(retryable, DomainError::ServiceUnavailable { .. }),
        "{retryable:?}"
    );

    let terminal = into_domain_error(
        &event,
        PrincipalLifecycleHookError::Terminal {
            detail: "x".to_owned(),
        },
    );
    assert!(
        matches!(terminal, DomainError::Internal { .. }),
        "{terminal:?}"
    );
}
