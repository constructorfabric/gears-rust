use toolkit_auth::TokenError;
use toolkit_security::{AuthNError, SecurityContext};
use uuid::{Uuid, uuid};

use super::{SignInFailure, WorkerIdentityError, WorkerSignIn};
use toolkit_gts::gts_id;

const TENANT_A: Uuid = uuid!("a0000000-0000-4000-8000-000000000001");
const TENANT_B: Uuid = uuid!("b0000000-0000-4000-8000-000000000002");
const WORKER_A: Uuid = uuid!("22000000-0000-4000-8000-000000000001");
const WORKER: &str = gts_id!("gts.fabrikam.finance.reports.worker.v1~");

fn context(subject_id: Uuid, subject_tenant_id: Uuid) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(subject_id)
        .subject_type(WORKER)
        .subject_tenant_id(subject_tenant_id)
        .build()
        .expect("a context with a subject and a tenant builds")
}

#[test]
fn an_identity_naming_no_caller_or_another_tenant_is_not_accepted() {
    // The last case configures the nil tenant itself, so only the nil check
    // refuses it: the tenant comparison alone would accept it.
    let outcomes = [
        ("own client", context(WORKER_A, TENANT_A), TENANT_A),
        ("nil subject", context(Uuid::nil(), TENANT_A), TENANT_A),
        ("nil tenant", context(WORKER_A, Uuid::nil()), TENANT_A),
        ("another tenant", context(WORKER_A, TENANT_B), TENANT_A),
        (
            "nil tenant configured",
            context(WORKER_A, Uuid::nil()),
            Uuid::nil(),
        ),
    ]
    .map(|(case, context, configured)| (case, WorkerSignIn::check_identity(&context, configured)));

    assert_eq!(
        outcomes,
        [
            ("own client", Ok(())),
            ("nil subject", Err(SignInFailure::NotAccepted)),
            ("nil tenant", Err(SignInFailure::NotAccepted)),
            ("another tenant", Err(SignInFailure::NotAccepted)),
            ("nil tenant configured", Err(SignInFailure::NotAccepted)),
        ]
    );
}

#[test]
fn resolver_failures_are_distinct_from_rejected_tokens_and_drop_peer_text() {
    let kinds = [
        AuthNError::InvalidToken,
        AuthNError::Unavailable,
        AuthNError::Other("private detail".to_owned()),
    ]
    .map(|error| SignInFailure::from(error).to_string());
    assert_eq!(kinds, ["not-accepted", "authn-unavailable", "authn-failed"]);
}

#[test]
fn a_token_error_maps_to_its_sign_in_kind() {
    let kinds = [
        TokenError::Http("OAuth2 token: connection refused".to_owned()),
        TokenError::InvalidResponse("OAuth2 token JSON parse failed".to_owned()),
        TokenError::UnsupportedTokenType("mac".to_owned()),
        TokenError::Shutdown,
    ]
    .map(SignInFailure::from);

    assert_eq!(
        kinds,
        [
            SignInFailure::Unreachable,
            SignInFailure::InvalidResponse,
            SignInFailure::InvalidResponse,
            SignInFailure::InvalidResponse,
        ]
    );
}

#[test]
fn a_sign_in_failure_displays_its_kind_tenant_and_client() {
    let texts = [
        SignInFailure::Refused { status: 401 },
        SignInFailure::Unreachable,
        SignInFailure::InvalidResponse,
        SignInFailure::NotAccepted,
    ]
    .map(|kind| {
        WorkerIdentityError {
            tenant_id: TENANT_A,
            client_id: "reports-worker-a".to_owned(),
            kind,
        }
        .to_string()
    });

    assert_eq!(
        texts,
        [
            "worker sign-in for tenant a0000000-0000-4000-8000-000000000001 as client \
             reports-worker-a failed: refused (HTTP 401)",
            "worker sign-in for tenant a0000000-0000-4000-8000-000000000001 as client \
             reports-worker-a failed: unreachable",
            "worker sign-in for tenant a0000000-0000-4000-8000-000000000001 as client \
             reports-worker-a failed: invalid-response",
            "worker sign-in for tenant a0000000-0000-4000-8000-000000000001 as client \
             reports-worker-a failed: not-accepted",
        ]
    );
}
