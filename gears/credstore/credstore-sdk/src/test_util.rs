// Updated: 2026-10-06 by Constructor Tech
//! Test-only [`CredStoreClientV2`] doubles, behind the `test-util` feature.
//!
//! A single configurable [`MockCredStoreClient`] covering the shapes consumers
//! exercise in tests, so each gear no longer hand-rolls its own:
//!
//! * [`MockCredStoreClient::empty`] — every `get`/`get_secret` resolves to
//!   `Ok(None)`;
//! * [`MockCredStoreClient::with_secrets`] — a keyed `(reference, value)` store;
//! * [`MockCredStoreClient::returning_raw_value`] — a fixed raw value for any
//!   reference (e.g. non-UTF-8 bytes to drive malformed-value paths);
//! * [`MockCredStoreClient::always_failing`] — every operation fails with
//!   a canonical `Internal` error.
//!
//! Only `get`/`get_secret`/`list`/`list_secrets` carry behaviour; the write half (`put`/
//! `patch`/`delete`) is a no-op that succeeds (or fails, in the
//! always-failing mode) to match, returning a placeholder validator — this
//! double is read-oriented, for consumers that only resolve credentials.
//! `list` and `list_secrets` return every stored reference as one unfiltered,
//! unpaginated item (they do not model the `OData` allowlist or cursor
//! semantics a real server enforces); `list` carries metadata only and
//! `list_secrets` the values.

use std::collections::HashMap;

use async_trait::async_trait;
use time::OffsetDateTime;
use toolkit_canonical_errors::{CanonicalError, Http, resource_error};
use toolkit_odata::{ODataQuery, Page, PageInfo};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::field::{BOUND_NOT_ON_CHAIN, INVALID_SELECT, SECRET_SELECT_FIELDS};
use crate::reason::failed_precondition::{RECORD_REPLACED, SECRET_EXPIRED};
use crate::{
    CredStoreClientV2, Credential, CredentialPatch, CredentialStatus, CredentialWrite, Fallback,
    InheritanceStatus, OwnRow, OwnerBound, OwnerId, PutOutcome, PutPrecondition, RecordMarker,
    Secret, SecretListItem, SecretRef, SecretType, SecretValidator, SecretValue, SharingMode,
    Validator, WritePrecondition,
};

#[resource_error(gts_id!("cf.core.credstore.credential.v1~"))]
struct CredentialScope;

fn backend_failure() -> CanonicalError {
    CanonicalError::internal("backend failure").create()
}

fn not_found() -> CanonicalError {
    CredentialScope::not_found("credential not found")
        .with_resource("credential")
        .create()
}

fn bound_not_on_chain() -> CanonicalError {
    CredentialScope::invalid_argument()
        .with_field_violation(
            "bound",
            "the bound is not on the caller's chain",
            BOUND_NOT_ON_CHAIN,
        )
        .create()
}

/// The `$select` allowlist of the real service (compared exactly, as it does).
fn is_selectable(field: &str) -> bool {
    [
        "reference",
        "type",
        "sharing",
        "status",
        "fallback",
        "expires_at",
        "inheritance",
        "version",
        "updated_at",
        "owner_id",
        "secret",
    ]
    .contains(&field)
}

fn invalid_select(reason: &'static str, detail: &str) -> CanonicalError {
    CredentialScope::invalid_argument()
        .with_field_violation("$select", detail, reason)
        .create()
}

fn secret_expired() -> CanonicalError {
    CredentialScope::failed_precondition()
        .with_precondition_violation(
            "secret",
            "the credential's secret has expired; renew the credential",
            SECRET_EXPIRED,
        )
        .with_override(Http::status_code(409))
        .create()
}

fn record_replaced() -> CanonicalError {
    CredentialScope::failed_precondition()
        .with_precondition_violation(
            "secret",
            "the record the value comes from is not the expected one",
            RECORD_REPLACED,
        )
        .with_override(Http::status_code(409))
        .create()
}

enum Behavior {
    /// `get`/`get_secret` return the mapped value for a known reference, else
    /// `Ok(None)`.
    Store(HashMap<String, Vec<u8>>),
    /// `get`/`get_secret` return this raw value for *any* reference.
    AnyValue(Vec<u8>),
    /// Every operation fails with a canonical `Internal` error.
    Failing,
    /// `get`/`get_secret` fail with a canonical `NotFound` error — a client
    /// implementation that reports the not-found surface as an error instead
    /// of `Ok(None)`.
    NotFound,
    /// `get` returns the record; `get_secret` fails with
    /// a canonical `FailedPrecondition` (`SECRET_EXPIRED`) for any reference.
    SecretExpired,
}

/// Configurable in-process [`CredStoreClientV2`] test double. See the module
/// docs for the available modes.
pub struct MockCredStoreClient {
    behavior: Behavior,
}

impl MockCredStoreClient {
    /// Empty store — every `get`/`get_secret` resolves to `Ok(None)`.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            behavior: Behavior::Store(HashMap::new()),
        }
    }

    /// Store seeded with `(reference, value)` pairs; an unknown reference
    /// resolves to `Ok(None)`. A leading `cred://` scheme prefix on a key is
    /// stripped, so callers using either the bare reference or the consumer's
    /// `cred://<ref>` spelling resolve identically.
    #[must_use]
    pub fn with_secrets(creds: Vec<(String, String)>) -> Self {
        let store = creds
            .into_iter()
            .map(|(k, v)| {
                let key = k.strip_prefix("cred://").unwrap_or(&k).to_owned();
                (key, v.into_bytes())
            })
            .collect();
        Self {
            behavior: Behavior::Store(store),
        }
    }

    /// Resolve *any* reference to this raw value — useful for exercising
    /// non-UTF-8 / malformed-value paths.
    #[must_use]
    pub fn returning_raw_value(value: Vec<u8>) -> Self {
        Self {
            behavior: Behavior::AnyValue(value),
        }
    }

    /// Every operation fails with a canonical `Internal` error — for
    /// error-handling paths.
    #[must_use]
    pub fn always_failing() -> Self {
        Self {
            behavior: Behavior::Failing,
        }
    }

    /// `get`/`get_secret` fail with a canonical `NotFound` error for any
    /// reference — for consumers hardening against clients that report the
    /// not-found surface as an error instead of `Ok(None)`.
    #[must_use]
    pub fn erroring_not_found() -> Self {
        Self {
            behavior: Behavior::NotFound,
        }
    }

    /// `get_secret` fails with a canonical `FailedPrecondition` (`SECRET_EXPIRED`) for any
    /// reference (and `get` returns the record) — for consumers exercising
    /// the expired-secret path.
    #[must_use]
    pub fn with_expired_secret() -> Self {
        Self {
            behavior: Behavior::SecretExpired,
        }
    }

    /// Build a canned [`Credential`] record with placeholder metadata (nil
    /// generation id, `generic` type, own/active, no expiry).
    fn credential(reference: &SecretRef) -> Credential {
        Credential {
            reference: reference.clone(),
            secret_type: SecretType::generic().gts_id().to_owned(),
            sharing: SharingMode::default(),
            inheritance: InheritanceStatus::Own,
            expires_at: None,
            own: Some(OwnRow {
                status: CredentialStatus::Active,
                fallback: Fallback::default(),
                updated_at: OffsetDateTime::UNIX_EPOCH,
                owner_id: OwnerId::nil(),
                validator: Self::validator(),
            }),
        }
    }

    /// Build a canned [`Secret`] wrapping `value` with placeholder metadata.
    fn secret(reference: &SecretRef, value: Vec<u8>) -> Secret {
        Secret {
            reference: reference.clone(),
            secret_type: SecretType::generic().gts_id().to_owned(),
            expires_at: None,
            secret: SecretValue::new(value),
            validator: SecretValidator::Strong(Self::validator()),
            record: Self::record_marker(reference),
        }
    }

    /// The mock's record marker: derived from the internal record id, which
    /// is the reference here because the mock store is seeded once and never
    /// recreates a record. A write does not change it.
    fn record_marker(reference: &SecretRef) -> RecordMarker {
        RecordMarker::new(format!("mock-record:{}", reference.as_ref()))
    }

    fn validator() -> Validator {
        Validator {
            id: Uuid::nil(),
            version: 1,
        }
    }

    fn write_result(&self) -> Result<(), CanonicalError> {
        match self.behavior {
            Behavior::Failing => Err(backend_failure()),
            Behavior::Store(_)
            | Behavior::AnyValue(_)
            | Behavior::NotFound
            | Behavior::SecretExpired => Ok(()),
        }
    }
}

#[async_trait]
impl CredStoreClientV2 for MockCredStoreClient {
    async fn get_record(
        &self,
        _ctx: &SecurityContext,
        key: &SecretRef,
    ) -> Result<Option<Credential>, CanonicalError> {
        match &self.behavior {
            Behavior::Store(store) => Ok(store
                .contains_key(key.as_ref())
                .then(|| Self::credential(key))),
            Behavior::AnyValue(_) | Behavior::SecretExpired => Ok(Some(Self::credential(key))),
            Behavior::Failing => Err(backend_failure()),
            Behavior::NotFound => Err(not_found()),
        }
    }

    async fn get_secret(
        &self,
        _ctx: &SecurityContext,
        key: &SecretRef,
    ) -> Result<Option<Secret>, CanonicalError> {
        match &self.behavior {
            Behavior::Store(store) => Ok(store
                .get(key.as_ref())
                .cloned()
                .map(|v| Self::secret(key, v))),
            Behavior::AnyValue(value) => Ok(Some(Self::secret(key, value.clone()))),
            Behavior::Failing => Err(backend_failure()),
            Behavior::NotFound => Err(not_found()),
            Behavior::SecretExpired => Err(secret_expired()),
        }
    }

    /// The mock models no hierarchy: the caller's chain is its own tenant, so
    /// a bound on the caller's tenant (in either mode) reads like
    /// `get_secret` and any other bound is `BOUND_NOT_ON_CHAIN`. A value whose
    /// record marker differs from `expect_record` is `RECORD_REPLACED`.
    async fn get_secret_within(
        &self,
        ctx: &SecurityContext,
        key: &SecretRef,
        bound: OwnerBound,
        expect_record: Option<&RecordMarker>,
    ) -> Result<Option<Secret>, CanonicalError> {
        if bound.tenant().0 != ctx.subject_tenant_id() {
            return Err(bound_not_on_chain());
        }
        let secret = self.get_secret(ctx, key).await?;
        match (secret, expect_record) {
            (Some(found), Some(expected)) if &found.record != expected => Err(record_replaced()),
            (found, _) => Ok(found),
        }
    }

    async fn put(
        &self,
        _ctx: &SecurityContext,
        _key: &SecretRef,
        _write: CredentialWrite,
        precondition: PutPrecondition,
    ) -> Result<PutOutcome, CanonicalError> {
        self.write_result().map(|()| PutOutcome {
            created: matches!(precondition, PutPrecondition::CreateOnly),
            validator: Self::validator(),
        })
    }

    async fn patch(
        &self,
        _ctx: &SecurityContext,
        _key: &SecretRef,
        _patch: CredentialPatch,
        _precondition: WritePrecondition,
    ) -> Result<Validator, CanonicalError> {
        self.write_result().map(|()| Self::validator())
    }

    async fn delete(
        &self,
        _ctx: &SecurityContext,
        _key: &SecretRef,
        _precondition: WritePrecondition,
    ) -> Result<(), CanonicalError> {
        self.write_result()
    }

    /// Minimal double: every stored reference is returned as one metadata
    /// item (unfiltered, unpaginated: this test double is read-oriented and
    /// does not model the `OData` allowlist, reduction, or cursor semantics a
    /// real server enforces). A `$select` naming `secret` is `INVALID_SELECT`,
    /// as on the real client.
    async fn list(
        &self,
        _ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<Credential>, CanonicalError> {
        let limit = query.limit.unwrap_or(50);
        if query
            .selected_fields()
            .is_some_and(|fields| fields.iter().any(|f| f == "secret" || !is_selectable(f)))
        {
            return Err(invalid_select(
                INVALID_SELECT,
                "the collection read of metadata selects only credential fields, not secret; use list_secrets",
            ));
        }
        match &self.behavior {
            Behavior::Failing => Err(backend_failure()),
            Behavior::NotFound | Behavior::AnyValue(_) | Behavior::SecretExpired => {
                Ok(Page::empty(limit))
            }
            Behavior::Store(store) => {
                let mut items: Vec<Credential> = store
                    .keys()
                    .filter_map(|k| {
                        let key = SecretRef::new(k.clone()).ok()?;
                        Some(Self::credential(&key))
                    })
                    .collect();
                items.sort_by(|a, b| a.reference.as_ref().cmp(b.reference.as_ref()));
                Ok(Page::new(
                    items,
                    PageInfo {
                        next_cursor: None,
                        prev_cursor: None,
                        limit,
                    },
                ))
            }
        }
    }

    /// Minimal double: every stored reference is returned as one item with
    /// its value (unfiltered, unpaginated, as [`Self::list`]). A `$select`
    /// naming a field other than `reference`, `type`, `expires_at` and
    /// `secret` is `SECRET_SELECT_FIELDS`, as on the real client; a valid
    /// `$select` does not change the item.
    async fn list_secrets(
        &self,
        _ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<SecretListItem>, CanonicalError> {
        let limit = query.limit.unwrap_or(50);
        if query
            .selected_fields()
            .is_some_and(|fields| fields.iter().any(|f| !is_selectable(f)))
        {
            return Err(invalid_select(INVALID_SELECT, "unsupported $select field"));
        }
        if query.selected_fields().is_some_and(|fields| {
            fields
                .iter()
                .any(|f| !["reference", "type", "expires_at", "secret"].contains(&f.as_str()))
        }) {
            return Err(invalid_select(
                SECRET_SELECT_FIELDS,
                "on the secret collection, $select may name only reference, type, expires_at, secret",
            ));
        }
        match &self.behavior {
            Behavior::Failing => Err(backend_failure()),
            Behavior::NotFound | Behavior::AnyValue(_) | Behavior::SecretExpired => {
                Ok(Page::empty(limit))
            }
            Behavior::Store(store) => {
                let mut items: Vec<SecretListItem> = store
                    .iter()
                    .filter_map(|(k, v)| {
                        let reference = SecretRef::new(k.clone()).ok()?;
                        Some(SecretListItem {
                            reference,
                            secret_type: SecretType::generic().gts_id().to_owned(),
                            expires_at: None,
                            secret: Some(SecretValue::new(v.clone())),
                        })
                    })
                    .collect();
                items.sort_by(|a, b| a.reference.as_ref().cmp(b.reference.as_ref()));
                Ok(Page::new(
                    items,
                    PageInfo {
                        next_cursor: None,
                        prev_cursor: None,
                        limit,
                    },
                ))
            }
        }
    }
}

// The whole module is already gated on the `test-util` feature in `lib.rs`.
#[cfg(test)]
#[path = "test_util_tests.rs"]
mod test_util_tests;
