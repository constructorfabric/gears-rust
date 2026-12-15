use super::*;
use crate::domain::system_actor::build_system_ctx;
use async_trait::async_trait;
use credstore_sdk::{
    Credential, CredentialPatch, CredentialWrite, PutOutcome, PutPrecondition, Secret,
    SecretListItem, SecretValidator, SecretValue, Validator, WritePrecondition,
};
use parking_lot::Mutex;
use secrecy::ExposeSecret;
use toolkit_canonical_errors::CanonicalError;
use toolkit_odata::{ODataQuery, Page};
use uuid::Uuid;

/// Stub serving one canned response (`Secret` is not `Clone` because
/// `SecretValue` isn't; we `take()` on first call).
#[domain_model]
#[derive(Default)]
struct StubClient {
    response: Mutex<Option<Secret>>,
}

#[async_trait]
impl CredStoreClientV2 for StubClient {
    async fn get_secret_within(
        &self,
        ctx: &SecurityContext,
        key: &SecretRef,
        _bound: credstore_sdk::OwnerBound,
        _expect_record: Option<&credstore_sdk::RecordMarker>,
    ) -> Result<Option<Secret>, CanonicalError> {
        self.get_secret(ctx, key).await
    }

    async fn list_secrets(
        &self,
        _ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<SecretListItem>, CanonicalError> {
        Ok(Page::empty(query.limit.unwrap_or(0)))
    }

    async fn get_record(
        &self,
        _ctx: &SecurityContext,
        _key: &SecretRef,
    ) -> Result<Option<Credential>, CanonicalError> {
        Ok(None)
    }

    async fn get_secret(
        &self,
        _ctx: &SecurityContext,
        _key: &SecretRef,
    ) -> Result<Option<Secret>, CanonicalError> {
        Ok(self.response.lock().take())
    }

    async fn put(
        &self,
        _ctx: &SecurityContext,
        _key: &SecretRef,
        _write: CredentialWrite,
        _precondition: PutPrecondition,
    ) -> Result<PutOutcome, CanonicalError> {
        Ok(PutOutcome {
            created: true,
            validator: Validator {
                id: Uuid::nil(),
                version: 1,
            },
        })
    }

    async fn patch(
        &self,
        _ctx: &SecurityContext,
        _key: &SecretRef,
        _patch: CredentialPatch,
        _precondition: WritePrecondition,
    ) -> Result<Validator, CanonicalError> {
        Ok(Validator {
            id: Uuid::nil(),
            version: 1,
        })
    }

    async fn delete(
        &self,
        _ctx: &SecurityContext,
        _key: &SecretRef,
        _precondition: WritePrecondition,
    ) -> Result<(), CanonicalError> {
        Ok(())
    }

    async fn list(
        &self,
        _ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<Credential>, CanonicalError> {
        Ok(Page::empty(query.limit.unwrap_or(0)))
    }
}

fn make_response(value: &str) -> Secret {
    Secret {
        reference: SecretRef::new("k").expect("valid SecretRef"),
        secret_type: String::new(),
        expires_at: None,
        secret: SecretValue::from(value),
        validator: SecretValidator::Strong(Validator {
            id: Uuid::nil(),
            version: 1,
        }),
        record: credstore_sdk::RecordMarker::new("test-record"),
    }
}

#[tokio::test]
async fn get_extracts_value_from_response() {
    let stub = Arc::new(StubClient {
        response: Mutex::new(Some(make_response("my-secret"))),
    });
    let ctx = build_system_ctx(Uuid::nil());
    let reader = CredStoreReader::new(stub, ctx);
    let key = SecretRef::new("k").expect("valid SecretRef");
    let got = reader.get(&key).await.expect("read ok");
    assert_eq!(
        got.as_ref().map(ExposeSecret::expose_secret),
        Some("my-secret"),
    );
}

#[tokio::test]
async fn missing_returns_none() {
    let stub = Arc::new(StubClient {
        response: Mutex::new(None),
    });
    let ctx = build_system_ctx(Uuid::nil());
    let reader = CredStoreReader::new(stub, ctx);
    let key = SecretRef::new("k").expect("valid SecretRef");
    assert!(reader.get(&key).await.expect("read ok").is_none());
}

#[tokio::test]
async fn non_utf8_value_surfaces_as_internal_error() {
    // 0xFF is not valid UTF-8 in any position.
    let stub = Arc::new(StubClient {
        response: Mutex::new(Some(Secret {
            reference: SecretRef::new("k").expect("valid SecretRef"),
            secret_type: String::new(),
            expires_at: None,
            secret: SecretValue::new(vec![0xFF, 0xFE, 0xFD]),
            validator: SecretValidator::Strong(Validator {
                id: Uuid::nil(),
                version: 1,
            }),
            record: credstore_sdk::RecordMarker::new("test-record"),
        })),
    });
    let ctx = build_system_ctx(Uuid::nil());
    let reader = CredStoreReader::new(stub, ctx);
    let key = SecretRef::new("k").expect("valid SecretRef");
    let err = reader.get(&key).await.expect_err("must reject non-UTF-8");
    assert!(matches!(err, CredStoreError::Internal { .. }));
}
