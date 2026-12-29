//! Unit tests for the error mappings in [`super`]: on the request path and
//! in the hard-delete pipeline.

use account_management_sdk::{PrincipalLifecycleEvent, PrincipalLifecycleHookError};
use uuid::Uuid;

use super::{into_domain_error, into_hook_error};
use crate::domain::error::DomainError;
use crate::domain::tenant::hooks::HookError;

#[test]
fn request_path_maps_retryable_to_service_unavailable_and_terminal_to_internal() {
    let event = PrincipalLifecycleEvent::UserDeprovisioned {
        tenant_id: Uuid::now_v7(),
        user_id: Uuid::now_v7(),
    };

    let retryable = into_domain_error(
        &event,
        PrincipalLifecycleHookError::Retryable {
            detail: "kc:GET /admin/realms/{realm} -> 502: upstream kc.internal".to_owned(),
        },
    );
    let DomainError::ServiceUnavailable { detail, .. } = &retryable else {
        panic!("{retryable:?}");
    };
    assert!(
        !detail.contains("kc.internal"),
        "the hook's text must not reach the client: {detail}"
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

#[test]
fn hard_delete_maps_retryable_to_retryable_and_terminal_to_terminal() {
    let retryable = into_hook_error(PrincipalLifecycleHookError::Retryable {
        detail: "x".to_owned(),
    });
    assert!(
        matches!(retryable, HookError::Retryable { .. }),
        "{retryable:?}"
    );

    let terminal = into_hook_error(PrincipalLifecycleHookError::Terminal {
        detail: "x".to_owned(),
    });
    assert!(
        matches!(terminal, HookError::Terminal { .. }),
        "{terminal:?}"
    );
}
