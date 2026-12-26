use std::time::Duration;

use toolkit_canonical_errors::CanonicalError;
use uuid::Uuid;

use super::{to_canonical, to_canonical_for_viewer};
use crate::domain::error::DomainError;

#[test]
fn an_outage_is_unavailable_and_keeps_the_time_of_the_next_try() {
    let outage = DomainError::ServiceUnavailable {
        detail: "no database".to_owned(),
        retry_after: Some(Duration::from_secs(7)),
        cause: None,
    };

    let err = to_canonical(outage);

    assert!(
        matches!(err, CanonicalError::ServiceUnavailable { .. }),
        "{err:?}"
    );
    assert_eq!(err.retry_after_seconds(), Some(7));
}

/// Neither an answer, such as "no such group", nor something that a caller can
/// change. The text of the domain can name somebody, so it does not get out. The
/// reader has logged it.
#[test]
fn every_other_error_is_internal_and_names_nobody() {
    let id = Uuid::from_u128(0xa11c_e000).to_string();
    let detail = || format!("about {id}");
    for err in [
        DomainError::internal(detail()),
        DomainError::Validation { detail: detail() },
        DomainError::AlreadyExists { detail: detail() },
        DomainError::IdpUnavailable { detail: detail() },
        DomainError::Aborted {
            reason: "SERIALIZATION_CONFLICT".to_owned(),
            detail: detail(),
        },
        DomainError::NotFound {
            detail: detail(),
            resource: id.clone(),
        },
    ] {
        let err = to_canonical(err);

        assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
        let text = format!("{err} {err:?}");
        assert!(!text.contains(&id), "{text}");
    }
}

// ── The directory ────────────────────────────────────────────────────

fn detail_about(id: &str) -> String {
    format!("about {id}")
}

/// A viewer cannot tell one refusal from another, and learns no reason.
#[test]
fn a_refusal_of_the_viewer_has_one_text() {
    let id = Uuid::from_u128(0xa11c_e000).to_string();
    let causes = [
        DomainError::NotFound {
            detail: detail_about(&id),
            resource: id.clone(),
        },
        DomainError::Validation {
            detail: detail_about(&id),
        },
    ];
    let with_cause = causes.map(|cause| Some(Box::new(cause) as _));

    let texts = with_cause.into_iter().chain([None]).map(|cause| {
        let err = to_canonical_for_viewer(DomainError::CrossTenantDenied { cause });
        assert!(
            matches!(err, CanonicalError::PermissionDenied { .. }),
            "{err:?}"
        );
        format!("{err} {err:?}")
    });

    let texts: Vec<_> = texts.collect();
    assert!(!texts[0].contains(&id), "{}", texts[0]);
    assert!(texts.iter().all(|text| *text == texts[0]), "{texts:?}");
}

#[test]
fn an_outage_behind_the_directory_is_unavailable() {
    for outage in [
        DomainError::service_unavailable("no policy"),
        DomainError::IdpUnavailable {
            detail: "no provider".to_owned(),
        },
    ] {
        let err = to_canonical_for_viewer(outage);

        assert!(
            matches!(err, CanonicalError::ServiceUnavailable { .. }),
            "{err:?}"
        );
    }
}

/// Only the types registry says that a credential is not accepted, and its text
/// stays behind.
#[test]
fn a_credential_that_is_not_accepted_is_unauthenticated() {
    let refusal = CanonicalError::unauthenticated()
        .with_reason("SIGNATURE_OF_ANN")
        .create();

    let err = to_canonical_for_viewer(DomainError::RegistryRefusedCaller(refusal));

    assert!(
        matches!(err, CanonicalError::Unauthenticated { .. }),
        "{err:?}"
    );
    assert!(!format!("{err} {err:?}").contains("ANN"), "{err:?}");
}

/// Also a "not found": a missing record is left out, and no question ends so.
#[test]
fn every_other_error_of_the_directory_is_internal_and_names_nobody() {
    let id = Uuid::from_u128(0xa11c_e000).to_string();
    let detail = || detail_about(&id);
    for err in [
        DomainError::internal(detail()),
        DomainError::Validation { detail: detail() },
        DomainError::NotFound {
            detail: detail(),
            resource: id.clone(),
        },
        DomainError::UserNotFound {
            detail: detail(),
            resource: id.clone(),
        },
    ] {
        let err = to_canonical_for_viewer(err);

        assert!(matches!(err, CanonicalError::Internal { .. }), "{err:?}");
        let text = format!("{err} {err:?}");
        assert!(!text.contains(&id), "{text}");
    }
}
