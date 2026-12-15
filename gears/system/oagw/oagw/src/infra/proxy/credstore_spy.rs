//! A [`CredStoreClientV2`] spy for the per-request secret reference tests
//! (ADR-0022): secrets with their own owner tenant, secret type and
//! visibility, the owner-bound check of `get_secret_within` over the tenant
//! chains it is given, and a record of every secret read with the
//! [`SecurityContext`] it ran under and the bound it passed.
//!
//! OAGW-local on purpose: the shared `credstore_sdk::test_util` mock stays
//! as it is.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use credstore_sdk::{
    CredStoreClientV2, Credential, CredentialPatch, CredentialWrite, OwnerBound, PutOutcome,
    PutPrecondition, RecordMarker, Secret, SecretListItem, SecretRef, SecretType, SecretValidator,
    SecretValue, TenantId, Validator, WritePrecondition,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::domain::test_support::cs_error;

/// A secret held by [`CredStoreSpy::with_entries`], with the metadata
/// its read returns. Built with [`SpySecret::new`] and the setters; the
/// defaults are a nil owner, the generic type and visibility to every
/// caller.
#[derive(Debug, Clone)]
pub struct SpySecret {
    reference: String,
    value: Vec<u8>,
    owner_tenant_id: TenantId,
    secret_type: String,
    visible_to_tenants: Option<Vec<Uuid>>,
    visible_to_subject: Option<Uuid>,
    /// Identity of the record: new for every entry, kept when the value is
    /// replaced, so it plays the part of the row id behind the record marker.
    record_id: Uuid,
}

impl SpySecret {
    /// A secret under `reference` (a leading `cred://` is stripped) holding
    /// `value`.
    #[must_use]
    pub fn new(reference: impl Into<String>, value: impl Into<Vec<u8>>) -> Self {
        let reference = reference.into();
        Self {
            reference: strip_scheme(&reference).to_owned(),
            value: value.into(),
            owner_tenant_id: TenantId::nil(),
            secret_type: SecretType::generic().gts_id().to_owned(),
            visible_to_tenants: None,
            visible_to_subject: None,
            record_id: Uuid::new_v4(),
        }
    }

    /// The tenant that owns the secret.
    #[must_use]
    pub fn owned_by(mut self, tenant: impl Into<Uuid>) -> Self {
        self.owner_tenant_id = TenantId(tenant.into());
        self
    }

    /// The full GTS type id the read returns.
    #[must_use]
    pub fn secret_type(mut self, secret_type: impl Into<String>) -> Self {
        self.secret_type = secret_type.into();
        self
    }

    /// Resolve only for callers whose subject tenant is one of `tenants`,
    /// as hierarchical resolution would. Without it every caller sees it.
    #[must_use]
    pub fn visible_to(mut self, tenants: impl IntoIterator<Item = Uuid>) -> Self {
        self.visible_to_tenants = Some(tenants.into_iter().collect());
        self
    }

    /// A `private` secret, resolving only for the subject `subject_id`.
    #[must_use]
    pub fn private_to(mut self, subject_id: Uuid) -> Self {
        self.visible_to_subject = Some(subject_id);
        self
    }

    fn admits(&self, ctx: &SecurityContext) -> bool {
        self.visible_to_tenants
            .as_ref()
            .is_none_or(|tenants| tenants.contains(&ctx.subject_tenant_id()))
            && self
                .visible_to_subject
                .is_none_or(|subject| subject == ctx.subject_id())
    }

    fn response(&self) -> Secret {
        Secret {
            reference: SecretRef::new(self.reference.clone()).expect("spy reference is valid"),
            secret_type: self.secret_type.clone(),
            expires_at: None,
            secret: SecretValue::new(self.value.clone()),
            validator: SecretValidator::Strong(Validator {
                id: Uuid::nil(),
                version: 1,
            }),
            record: self.marker(),
        }
    }

    /// The record marker of the entry: it does not change when the value is
    /// replaced and is different for another entry.
    fn marker(&self) -> RecordMarker {
        RecordMarker::new(format!("spy-record:{}", self.record_id))
    }
}

/// One secret read the mock answered: the reference asked for (as the caller
/// passed it), the context it ran under and the bound a `get_secret_within`
/// passed.
#[derive(Debug, Clone)]
pub struct RecordedGet {
    /// The reference passed to the read.
    pub reference: String,
    /// The security context passed to the read.
    pub ctx: SecurityContext,
    /// The bound tenant of a `get_secret_within`; `None` for a plain `get_secret`.
    pub bound: Option<Uuid>,
}

enum Behavior {
    /// `get` returns the first entry for the reference that admits the
    /// caller, else `Ok(None)`.
    Store(Mutex<Vec<SpySecret>>),
    /// Every operation fails with a canonical `Internal` error.
    Failing,
    /// `get` never completes.
    Pending,
    /// Every operation fails with the error the function builds.
    Error(fn() -> CanonicalError),
}

/// Configurable in-process [`CredStoreClientV2`] test double. See the module
/// docs for the available modes.
pub struct CredStoreSpy {
    behavior: Behavior,
    /// How long each read waits before it answers.
    get_delay: Option<Duration>,
    /// Each caller tenant's chain, `[self, parent, ..., root]`; a tenant
    /// that is not listed has a chain of its own.
    chains: HashMap<Uuid, Vec<Uuid>>,
    gets: Mutex<Vec<RecordedGet>>,
}

fn strip_scheme(reference: &str) -> &str {
    reference.strip_prefix("cred://").unwrap_or(reference)
}

impl CredStoreSpy {
    fn with_behavior(behavior: Behavior) -> Self {
        Self {
            behavior,
            get_delay: None,
            chains: HashMap::new(),
            gets: Mutex::new(Vec::new()),
        }
    }

    /// Empty store — every `get` resolves to `Ok(None)`.
    #[must_use]
    pub fn empty() -> Self {
        Self::with_entries(Vec::new())
    }

    /// Store seeded with `entries`. `get` returns the first entry under the
    /// reference that admits the caller ([`SpySecret::visible_to`],
    /// [`SpySecret::private_to`]), so list a tenant's own secret before an
    /// ancestor's shared one of the same name to model hierarchical
    /// resolution.
    #[must_use]
    pub fn with_entries(entries: Vec<SpySecret>) -> Self {
        Self::with_behavior(Behavior::Store(Mutex::new(entries)))
    }

    /// Every operation fails with a canonical `Internal` error, for
    /// error-handling paths.
    #[must_use]
    pub fn always_failing() -> Self {
        Self::with_behavior(Behavior::Failing)
    }

    /// Reads never complete, for timeout paths. Writes succeed.
    #[must_use]
    pub fn never_answering() -> Self {
        Self::with_behavior(Behavior::Pending)
    }

    /// Every operation fails with the error `error` builds, for the mapping
    /// of each kind of credential store failure.
    #[must_use]
    pub fn failing_with(error: fn() -> CanonicalError) -> Self {
        Self::with_behavior(Behavior::Error(error))
    }

    /// Each read waits `delay` before it answers, for deadline paths.
    #[must_use]
    pub fn answering_after(mut self, delay: Duration) -> Self {
        self.get_delay = Some(delay);
        self
    }

    /// The tenant chains the owner-bound check of `get_secret_within` runs
    /// over: each caller tenant maps to `[self, parent, ..., root]`.
    #[must_use]
    pub fn with_chains(mut self, chains: HashMap<Uuid, Vec<Uuid>>) -> Self {
        self.chains = chains;
        self
    }

    /// Add `secret` after the existing entries of a store built with
    /// [`Self::with_secrets`], [`Self::with_entries`] or [`Self::empty`].
    /// Returns `false`, adding nothing, when the mock is not a store.
    pub fn add_secret(&self, secret: SpySecret) -> bool {
        self.entries().map(|mut e| e.push(secret)).is_some()
    }

    /// Replace the value of every entry under `reference` (rotation). Returns
    /// how many entries changed (none when the mock is not a store).
    pub fn set_value(&self, reference: &str, value: impl Into<Vec<u8>>) -> usize {
        let reference = strip_scheme(reference);
        let value = value.into();
        let Some(mut entries) = self.entries() else {
            return 0;
        };
        let mut changed = 0;
        for entry in entries.iter_mut().filter(|e| e.reference == reference) {
            entry.value.clone_from(&value);
            changed += 1;
        }
        changed
    }

    /// Every secret read so far, in order, with the context it ran under.
    #[must_use]
    pub fn gets(&self) -> Vec<RecordedGet> {
        self.recorded().clone()
    }

    /// Forget the recorded reads.
    pub fn clear_gets(&self) {
        self.recorded().clear();
    }

    fn recorded(&self) -> MutexGuard<'_, Vec<RecordedGet>> {
        self.gets.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn entries(&self) -> Option<MutexGuard<'_, Vec<SpySecret>>> {
        match &self.behavior {
            Behavior::Store(entries) => {
                Some(entries.lock().unwrap_or_else(PoisonError::into_inner))
            }
            Behavior::Failing | Behavior::Pending | Behavior::Error(_) => None,
        }
    }

    fn write_result(&self) -> Result<(), CanonicalError> {
        match self.behavior {
            Behavior::Failing => Err(cs_error::internal("backend failure")),
            Behavior::Error(error) => Err(error()),
            Behavior::Store(_) | Behavior::Pending => Ok(()),
        }
    }

    fn validator() -> Validator {
        Validator {
            id: Uuid::nil(),
            version: 1,
        }
    }

    /// The shared read: record it, wait out the delay, then answer from the
    /// store. A bound is checked against the caller's chain, and the entry's
    /// owner against the bound, as `CredStore` does inside `get_secret_within`.
    async fn read(
        &self,
        ctx: &SecurityContext,
        key: &SecretRef,
        bound: Option<OwnerBound>,
        expect_record: Option<&RecordMarker>,
    ) -> Result<Option<Secret>, CanonicalError> {
        self.recorded().push(RecordedGet {
            reference: key.as_ref().to_owned(),
            ctx: ctx.clone(),
            bound: bound.map(|b| b.tenant().0),
        });
        if let Some(delay) = self.get_delay {
            tokio::time::sleep(delay).await;
        }
        match &self.behavior {
            Behavior::Store(entries) => {
                let caller = ctx.subject_tenant_id();
                let chain = self
                    .chains
                    .get(&caller)
                    .cloned()
                    .unwrap_or_else(|| vec![caller]);
                let position = |t: Uuid| chain.iter().position(|c| *c == t);
                let bound_position = match bound {
                    Some(bound) => {
                        Some(position(bound.tenant().0).ok_or_else(cs_error::bound_not_on_chain)?)
                    }
                    None => None,
                };
                let found = entries
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .iter()
                    .find(|e| {
                        e.reference == key.as_ref()
                            && e.admits(ctx)
                            // `Exactly`: entries of tenants below the bound
                            // take no part in the resolution.
                            && !matches!(
                                (bound, position(e.owner_tenant_id.0)),
                                (Some(OwnerBound::Exactly(_)), Some(owner))
                                    if Some(owner) < bound_position
                            )
                    })
                    .cloned();
                let Some(entry) = found else {
                    return Ok(None);
                };
                if let Some(bound_position) = bound_position {
                    match position(entry.owner_tenant_id.0) {
                        Some(owner) if owner <= bound_position => {}
                        _ => return Err(cs_error::owner_above_bound()),
                    }
                }
                if let Some(expected) = expect_record
                    && &entry.marker() != expected
                {
                    return Err(cs_error::record_replaced());
                }
                Ok(Some(entry.response()))
            }
            Behavior::Failing => Err(cs_error::internal("backend failure")),
            Behavior::Error(error) => Err(error()),
            Behavior::Pending => std::future::pending().await,
        }
    }
}

#[async_trait]
impl CredStoreClientV2 for CredStoreSpy {
    async fn get_record(
        &self,
        _ctx: &SecurityContext,
        _key: &SecretRef,
    ) -> Result<Option<Credential>, CanonicalError> {
        self.write_result().map(|()| None)
    }

    async fn get_secret(
        &self,
        ctx: &SecurityContext,
        key: &SecretRef,
    ) -> Result<Option<Secret>, CanonicalError> {
        self.read(ctx, key, None, None).await
    }

    async fn get_secret_within(
        &self,
        ctx: &SecurityContext,
        key: &SecretRef,
        bound: OwnerBound,
        expect_record: Option<&RecordMarker>,
    ) -> Result<Option<Secret>, CanonicalError> {
        self.read(ctx, key, Some(bound), expect_record).await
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

    async fn list(
        &self,
        _ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<Credential>, CanonicalError> {
        self.write_result()
            .map(|()| Page::empty(query.limit.unwrap_or(50)))
    }

    async fn list_secrets(
        &self,
        _ctx: &SecurityContext,
        query: &ODataQuery,
    ) -> Result<Page<SecretListItem>, CanonicalError> {
        self.write_result()
            .map(|()| Page::empty(query.limit.unwrap_or(50)))
    }
}
