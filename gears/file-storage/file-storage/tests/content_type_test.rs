//! The declared MIME type against the content: signature aliases, the stored type, the policy at
//! ticket issue and at finalize, and the type declared for a new version.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use bytes::Bytes;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use file_storage::domain::error::DomainError;
use file_storage::domain::policy::{MimeSizeOverride, PolicyBody, PolicyScope, SizeLimits};
use file_storage::infra::backend::{LocalFsBackend, StorageBackend};
use file_storage::infra::content::hash;
use file_storage_sdk::{FileVersion, VersionStatus};

mod common;
use common::{Stack, StackBuilder, backend_path, bare_file, ctx, put_claims, put_part};

/// The start of a RIFF/WAVE file, which is detected as `audio/x-wav`.
const WAV: &[u8] = b"RIFF\x24\x00\x00\x00WAVEfmt \x10\x00\x00\x00\x01\x00\x01\x00";
const PNG: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
const PDF: &[u8] = b"%PDF-1.4\n";
/// Content without a recognizable signature.
const CSV: &[u8] = b"a,b\n1,2\n";
/// Names of `text/csv` that a policy entry for `text/csv` does not match as written.
const DECORATED_CSV: [&str; 2] = ["text/csv; charset=utf-8", "Text/CSV"];

fn len(bytes: &[u8]) -> u64 {
    bytes.len() as u64
}

/// The three ways an upload is finalized.
#[derive(Debug, Clone, Copy)]
enum Finalize {
    ByCaller,
    ByToken,
    Multipart,
}

const ALL: [Finalize; 3] = [Finalize::ByCaller, Finalize::ByToken, Finalize::Multipart];

/// Uploads `bytes` declared as `declared` to a new file and finalizes them.
///
/// `before_finalize` is a policy to set once the ticket is issued. Returns the finalize result and
/// the version row after it; an error at ticket issue is the outer `Err`.
async fn upload(
    s: &Stack,
    ctx: &SecurityContext,
    how: Finalize,
    declared: &str,
    bytes: &'static [u8],
    before_finalize: Option<PolicyBody>,
) -> Result<(Result<(), DomainError>, FileVersion), DomainError> {
    let (file_id, version_id, plan) = if matches!(how, Finalize::Multipart) {
        let file_id = file_storage_id(s, ctx).await;
        let plan = s
            .msvc
            .initiate_multipart_upload(ctx, file_id, declared, len(bytes), None, false)
            .await?;
        let data = Bytes::from_static(bytes);
        put_part(&s.multipart_store, &s.backend, &plan, file_id, 1, data).await;
        (file_id, plan.version_id, Some(plan))
    } else {
        let file = common::new_file_of("upload.bin", declared);
        let ticket = s.svc.create_file(ctx, file, None, false).await?;
        s.backend
            .put(
                &backend_path(ticket.file_id, ticket.version_id),
                Bytes::from_static(bytes),
            )
            .await
            .unwrap();
        (ticket.file_id, ticket.version_id, None)
    };
    if let Some(body) = before_finalize {
        set_policy(s, ctx, body).await;
    }

    let size = i64::try_from(bytes.len()).unwrap();
    let digest = hash::sha256(bytes);
    let result = match (how, plan) {
        (Finalize::Multipart, Some(plan)) => s
            .msvc
            .complete_multipart_upload(ctx, file_id, plan.upload_id, None)
            .await
            .map(drop),
        (Finalize::ByToken, _) => {
            let path = backend_path(file_id, version_id);
            let claims = put_claims(file_id, version_id, path, false);
            s.svc
                .finalize_upload_by_token(&claims, size, digest)
                .await
                .map(drop)
        }
        _ => s
            .svc
            .finalize_upload(ctx, file_id, version_id, size, digest)
            .await
            .map(drop),
    };
    let version = s
        .store
        .get_version(file_id, version_id)
        .await
        .unwrap()
        .unwrap();
    Ok((result, version))
}

/// A file created directly in the store's default state, whatever the tenant policy allows.
async fn file_storage_id(s: &Stack, ctx: &SecurityContext) -> Uuid {
    common::seed_files(
        &s.db,
        ctx.subject_tenant_id(),
        ctx.subject_id(),
        &[time::OffsetDateTime::now_utc()],
    )
    .await[0]
}

async fn set_policy(s: &Stack, ctx: &SecurityContext, body: PolicyBody) {
    s.psvc
        .set_policy(ctx, PolicyScope::Tenant, None, body)
        .await
        .unwrap();
}

fn allow(types: &[&str]) -> PolicyBody {
    PolicyBody {
        allowed_mime_types: types.iter().map(|t| (*t).to_owned()).collect(),
        ..PolicyBody::default()
    }
}

fn limit(mime: &str, max_bytes: u64) -> PolicyBody {
    PolicyBody {
        size_limits: SizeLimits {
            max_bytes: None,
            per_mime: vec![MimeSizeOverride {
                mime: mime.to_owned(),
                max_bytes,
            }],
        },
        ..PolicyBody::default()
    }
}

async fn stack() -> (Stack, SecurityContext) {
    (
        StackBuilder::new("content-type").build().await,
        ctx(Uuid::now_v7()),
    )
}

/// WAV content is accepted under either of its names, and the declared name is what is stored.
#[tokio::test]
async fn wav_is_accepted_under_both_names_and_stored_as_declared() {
    let (s, ctx) = stack().await;
    for how in ALL {
        for (declared, stored) in [
            ("audio/wav", "audio/wav"),
            ("audio/x-wav", "audio/x-wav"),
            ("Audio/WAV; codecs=1", "audio/wav"),
        ] {
            let (result, version) = upload(&s, &ctx, how, declared, WAV, None).await.unwrap();
            result.unwrap_or_else(|e| panic!("{how:?} {declared}: {e:?}"));
            assert_eq!(version.status, VersionStatus::Available);
            assert_eq!(version.mime_type, stored, "{how:?} {declared}");
        }
    }
}

/// The alias does not loosen the signature check in either direction.
#[tokio::test]
async fn wav_alias_accepts_no_other_signature() {
    let (s, ctx) = stack().await;
    for how in ALL {
        for (declared, bytes) in [("audio/wav", PNG), ("audio/mpeg", WAV)] {
            let (result, version) = upload(&s, &ctx, how, declared, bytes, None).await.unwrap();
            assert!(
                matches!(result, Err(DomainError::MimeMismatch { .. })),
                "{how:?} {declared}: got {result:?}"
            );
            assert_eq!(version.status, VersionStatus::Pending);
            assert_eq!(version.mime_type, declared);
        }
    }
}

/// Policies see the two WAV names as different types: only the declared one has to be allowed.
#[tokio::test]
async fn allowed_types_apply_to_the_declared_wav_name() {
    for how in ALL {
        let (s, ctx) = stack().await;
        set_policy(&s, &ctx, allow(&["audio/wav"])).await;
        let (result, _) = upload(&s, &ctx, how, "audio/wav", WAV, None).await.unwrap();
        result.unwrap_or_else(|e| panic!("{how:?}: {e:?}"));

        let err = upload(&s, &ctx, how, "audio/x-wav", WAV, None)
            .await
            .map(drop)
            .unwrap_err();
        assert!(
            matches!(err, DomainError::PolicyMimeNotAllowed { .. }),
            "{how:?}: got {err:?}"
        );
    }
}

/// The size limits of the declared and of the detected name both apply.
#[tokio::test]
async fn size_limits_of_both_wav_names_apply() {
    for how in ALL {
        for limited in ["audio/wav", "audio/x-wav"] {
            for (max_bytes, accepted) in [(len(WAV), true), (len(WAV) - 1, false)] {
                let (s, ctx) = stack().await;
                let row = format!("{how:?}, {limited} <= {max_bytes}");
                // Set after the ticket, so that finalize is what enforces it.
                let policy = Some(limit(limited, max_bytes));
                let (result, version) = upload(&s, &ctx, how, "audio/wav", WAV, policy)
                    .await
                    .unwrap();
                if accepted {
                    result.unwrap_or_else(|e| panic!("{row}: {e:?}"));
                } else {
                    assert!(
                        matches!(result, Err(DomainError::PolicySizeExceeded { .. })),
                        "{row}: got {result:?}"
                    );
                    assert_eq!(version.status, VersionStatus::Pending, "{row}");
                }
            }
        }
    }
}

/// A type that the policy stopped allowing after the ticket was issued is rejected at finalize.
/// The name to persist counts as well as the declared one, the detected alias does not.
#[tokio::test]
async fn allowed_types_are_checked_again_at_finalize() {
    for how in ALL {
        for (declared, bytes, allowed, accepted) in [
            ("audio/wav", WAV, "image/*", false),
            ("audio/wav", WAV, "audio/x-wav", false),
            ("Image/PNG", PNG, "image/png", true),
            ("Image/PNG", PNG, "Image/PNG", true),
        ] {
            let (s, ctx) = stack().await;
            let row = format!("{how:?}: {declared} under {allowed}");
            let policy = Some(allow(&[allowed]));
            let (result, version) = upload(&s, &ctx, how, declared, bytes, policy)
                .await
                .unwrap();
            if accepted {
                result.unwrap_or_else(|e| panic!("{row}: {e:?}"));
                assert_eq!(version.mime_type, "image/png", "{row}");
            } else {
                assert!(
                    matches!(result, Err(DomainError::PolicyMimeNotAllowed { .. })),
                    "{row}: got {result:?}"
                );
                assert_eq!(version.status, VersionStatus::Pending, "{row}");
            }
        }
    }
}

/// Parameters or upper case in the type declared for a new version do not avoid the size limit of
/// the bare type, and do not match an allowed type either.
#[tokio::test]
async fn decorated_type_of_a_new_version_is_under_the_policy_of_the_bare_type() {
    let (s, ctx) = stack().await;
    let file_id = bare_file(&s.svc, &ctx).await;

    set_policy(&s, &ctx, limit("text/csv", 7)).await;
    for mime in DECORATED_CSV {
        let ticket = s
            .svc
            .presign_version(&ctx, file_id, Some(mime.to_owned()))
            .await
            .unwrap();
        assert_eq!(max_size_of(&s, &ticket.upload_url), Some(7), "{mime}");
        assert_eq!(mime_of(&s, file_id, ticket.version_id).await, mime);
    }

    set_policy(&s, &ctx, allow(&["text/csv"])).await;
    for mime in DECORATED_CSV {
        let err = s
            .svc
            .presign_version(&ctx, file_id, Some(mime.to_owned()))
            .await
            .map(drop)
            .unwrap_err();
        assert!(
            matches!(err, DomainError::PolicyMimeNotAllowed { .. }),
            "{mime}: got {err:?}"
        );
    }
}

/// The first upload of a file is under the limit of the bare type as well, when its ticket is
/// issued and for a multipart plan.
#[tokio::test]
async fn decorated_type_of_a_first_upload_is_under_the_size_limit_of_the_bare_type() {
    let (s, ctx) = stack().await;
    set_policy(&s, &ctx, limit("text/csv", len(CSV) - 1)).await;
    for mime in DECORATED_CSV {
        let ticket = s
            .svc
            .create_file(&ctx, common::new_file_of("a.csv", mime), None, false)
            .await
            .unwrap();
        assert_eq!(
            max_size_of(&s, &ticket.upload_url),
            Some(len(CSV) - 1),
            "{mime}"
        );

        let err = upload(&s, &ctx, Finalize::Multipart, mime, CSV, None)
            .await
            .map(drop)
            .unwrap_err();
        assert!(
            matches!(err, DomainError::PolicySizeExceeded { .. }),
            "{mime}: got {err:?}"
        );
    }
}

/// A limit on the bare type that is set after the ticket was issued is enforced at finalize, for
/// content without a signature too. Accepted content keeps its declaration verbatim.
#[tokio::test]
async fn size_limit_of_the_bare_type_is_checked_again_at_finalize() {
    for how in ALL {
        for mime in DECORATED_CSV {
            for (max_bytes, accepted) in [(len(CSV), true), (len(CSV) - 1, false)] {
                let (s, ctx) = stack().await;
                let row = format!("{how:?}, {mime} <= {max_bytes}");
                let policy = Some(limit("text/csv", max_bytes));
                let (result, version) = upload(&s, &ctx, how, mime, CSV, policy).await.unwrap();
                assert_eq!(version.mime_type, mime, "{row}");
                if accepted {
                    result.unwrap_or_else(|e| panic!("{row}: {e:?}"));
                    assert_eq!(version.status, VersionStatus::Available, "{row}");
                } else {
                    assert!(
                        matches!(result, Err(DomainError::PolicySizeExceeded { .. })),
                        "{row}: got {result:?}"
                    );
                    assert_eq!(version.status, VersionStatus::Pending, "{row}");
                }
            }
        }
    }
}

/// The same for a new version, whether its type is declared or taken from the bound content. A
/// version of a file without content stays `application/octet-stream`, which the limit does not
/// concern.
#[tokio::test]
async fn size_limit_set_after_presign_applies_to_a_new_version() {
    let (s, ctx) = stack().await;
    let decorated = DECORATED_CSV[0];
    let presign = |file_id: Uuid, mime: Option<&str>| {
        let mime = mime.map(str::to_owned);
        let (svc, ctx) = (&s.svc, &ctx);
        async move {
            svc.presign_version(ctx, file_id, mime)
                .await
                .unwrap()
                .version_id
        }
    };
    let file_id = bare_file(&s.svc, &ctx).await;
    let first = presign(file_id, Some(decorated)).await;
    finalize_version(&s, &ctx, file_id, first, CSV)
        .await
        .unwrap();
    s.svc.bind(&ctx, file_id, first, None).await.unwrap();

    let declared = presign(file_id, Some(decorated)).await;
    let inherited = presign(file_id, None).await;
    let unbound_file = bare_file(&s.svc, &ctx).await;
    let default = presign(unbound_file, None).await;
    set_policy(&s, &ctx, limit("text/csv", len(CSV) - 1)).await;

    for version_id in [declared, inherited] {
        assert_eq!(mime_of(&s, file_id, version_id).await, decorated);
        let err = finalize_version(&s, &ctx, file_id, version_id, CSV)
            .await
            .unwrap_err();
        assert!(
            matches!(err, DomainError::PolicySizeExceeded { .. }),
            "got {err:?}"
        );
    }
    finalize_version(&s, &ctx, unbound_file, default, CSV)
        .await
        .unwrap();
    assert_eq!(
        mime_of(&s, unbound_file, default).await,
        "application/octet-stream"
    );
}

/// The size limit that an upload URL carries to the sidecar.
fn max_size_of(s: &Stack, upload_url: &str) -> Option<u64> {
    s.issuer
        .verifier()
        .verify(
            common::token_of(upload_url),
            time::OffsetDateTime::now_utc(),
        )
        .unwrap()
        .upload
        .max_size
}

/// Finalizes `bytes` as `version_id` of `file_id`.
async fn finalize_version(
    s: &Stack,
    ctx: &SecurityContext,
    file_id: Uuid,
    version_id: Uuid,
    bytes: &'static [u8],
) -> Result<(), DomainError> {
    s.backend
        .put(
            &backend_path(file_id, version_id),
            Bytes::from_static(bytes),
        )
        .await
        .unwrap();
    s.svc
        .finalize_upload(
            ctx,
            file_id,
            version_id,
            i64::try_from(bytes.len()).unwrap(),
            hash::sha256(bytes),
        )
        .await
        .map(drop)
}

async fn mime_of(s: &Stack, file_id: Uuid, version_id: Uuid) -> String {
    s.store
        .get_version(file_id, version_id)
        .await
        .unwrap()
        .unwrap()
        .mime_type
}

/// A first upload of a PNG failed, so the file has no content: only a declared type lets the
/// retry through, because the default `application/octet-stream` contradicts the PNG signature.
#[tokio::test]
async fn retry_of_a_png_on_an_unbound_file_needs_the_declared_type() {
    let dir = tempfile::tempdir().unwrap();
    let local: Arc<dyn StorageBackend> = Arc::new(LocalFsBackend::new("local-fs", dir.path()));
    let s = StackBuilder::new("content-type")
        .backends(vec![local], "local-fs")
        .build()
        .await;
    let ctx = ctx(Uuid::now_v7());
    let file = common::new_file_of("photo.png", "image/png");
    let file_id = s
        .svc
        .create_file(&ctx, file, None, false)
        .await
        .unwrap()
        .file_id;

    let presign = |mime: Option<&str>| {
        let mime = mime.map(str::to_owned);
        let (svc, ctx) = (&s.svc, &ctx);
        async move {
            svc.presign_version(ctx, file_id, mime)
                .await
                .unwrap()
                .version_id
        }
    };

    let undeclared = presign(None).await;
    assert_eq!(
        mime_of(&s, file_id, undeclared).await,
        "application/octet-stream"
    );
    let err = finalize_version(&s, &ctx, file_id, undeclared, PNG)
        .await
        .unwrap_err();
    assert!(
        matches!(err, DomainError::MimeMismatch { .. }),
        "got {err:?}"
    );

    let wrong = presign(Some("image/png")).await;
    let err = finalize_version(&s, &ctx, file_id, wrong, PDF)
        .await
        .unwrap_err();
    assert!(
        matches!(err, DomainError::MimeMismatch { .. }),
        "got {err:?}"
    );

    let declared = presign(Some("image/png")).await;
    finalize_version(&s, &ctx, file_id, declared, PNG)
        .await
        .unwrap();
    let bound = s.svc.bind(&ctx, file_id, declared, None).await.unwrap();
    assert_eq!(bound.content_id, Some(declared));
    assert_eq!(mime_of(&s, file_id, declared).await, "image/png");

    // With content bound, a version without a declaration takes its type; a declaration wins.
    let inherited = presign(None).await;
    assert_eq!(mime_of(&s, file_id, inherited).await, "image/png");
    let changed = presign(Some("application/pdf")).await;
    finalize_version(&s, &ctx, file_id, changed, PDF)
        .await
        .unwrap();
    assert_eq!(mime_of(&s, file_id, changed).await, "application/pdf");
}

/// The policy applies to the type declared for a new version when the ticket is issued, and again
/// at finalize.
#[tokio::test]
async fn policy_applies_to_the_type_declared_for_a_new_version() {
    let (s, ctx) = stack().await;
    let file_id = bare_file(&s.svc, &ctx).await;
    set_policy(&s, &ctx, allow(&["image/png"])).await;

    for (mime, allowed) in [
        (Some("image/png"), true),
        (Some("application/pdf"), false),
        // The default `application/octet-stream`.
        (None, false),
    ] {
        let result = s
            .svc
            .presign_version(&ctx, file_id, mime.map(str::to_owned))
            .await;
        match result {
            Ok(_) => assert!(allowed, "{mime:?} must be rejected"),
            Err(DomainError::PolicyMimeNotAllowed { .. }) => assert!(!allowed, "{mime:?}"),
            Err(other) => panic!("{mime:?}: got {other:?}"),
        }
    }

    // The limit of the declared type goes into the ticket.
    set_policy(&s, &ctx, limit("image/png", len(PNG) - 1)).await;
    let ticket = s
        .svc
        .presign_version(&ctx, file_id, Some("image/png".to_owned()))
        .await
        .unwrap();
    assert_eq!(max_size_of(&s, &ticket.upload_url), Some(len(PNG) - 1));
    let err = finalize_version(&s, &ctx, file_id, ticket.version_id, PNG)
        .await
        .unwrap_err();
    assert!(
        matches!(err, DomainError::PolicySizeExceeded { .. }),
        "got {err:?}"
    );

    set_policy(&s, &ctx, allow(&["text/plain"])).await;
    let err = finalize_version(&s, &ctx, file_id, ticket.version_id, PNG)
        .await
        .unwrap_err();
    assert!(
        matches!(err, DomainError::PolicyMimeNotAllowed { .. }),
        "got {err:?}"
    );
}
