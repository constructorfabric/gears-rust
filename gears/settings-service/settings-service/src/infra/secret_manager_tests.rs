//! The adapter against a store that behaves like credstore's client: entries
//! keyed by tenant, owner and reference, create-only conflicts, existence
//! preconditions.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use credstore_sdk::{
    CredStoreClientV2, Credential, CredentialPatch, CredentialWrite, PutOutcome, PutPrecondition,
    Secret, SecretListItem, SecretRef, SecretValidator, SecretValue, SecretWrite, SharingMode,
    TenantId, Validator, WritePrecondition,
};
use secrecy::ExposeSecret;
use serde_json::json;
use toolkit_canonical_errors::{CanonicalError, Http, resource_error};
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::CredStoreSecretManager;
use crate::domain::error::DomainError;
use crate::domain::ports::SecretManager;

const KEY: &str = "gts.cf.core.settings.setting_type.v1~cf.demo.security.api_token.v1~";

#[resource_error(gts_id!("cf.core.credstore.credential.v1~"))]
struct CredentialScope;

fn not_found() -> CanonicalError {
    CredentialScope::not_found("credential not found")
        .with_resource("credential")
        .create()
}

fn already_exists() -> CanonicalError {
    CredentialScope::already_exists("credential already exists")
        .with_resource("credential")
        .create()
}

fn type_required() -> CanonicalError {
    CredentialScope::invalid_argument()
        .with_field_violation(
            "type",
            "a create must name the secret type",
            credstore_sdk::field::TYPE_REQUIRED,
        )
        .create()
}

fn precondition_failed() -> CanonicalError {
    CredentialScope::aborted("write precondition failed")
        .with_reason(credstore_sdk::reason::aborted::OPTIMISTIC_LOCK_FAILURE)
        .create()
}

fn secret_expired() -> CanonicalError {
    CredentialScope::failed_precondition()
        .with_precondition_violation(
            "secret",
            "the credential's secret has expired",
            credstore_sdk::reason::failed_precondition::SECRET_EXPIRED,
        )
        .with_override(Http::status_code(409))
        .create()
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Slot {
    tenant: Uuid,
    owner: Uuid,
    reference: String,
    sharing: String,
}

#[derive(Default)]
struct MemoryCredStore {
    entries: Mutex<HashMap<Slot, Vec<u8>>>,
    /// The token scopes each presented context carried, in call order. The
    /// store is a stand-in for one that enforces them before RBAC is asked.
    presented_scopes: Mutex<Vec<Vec<String>>>,
    /// The subject type each presented context carried, in call order: what
    /// decides which principal type the grant is looked up for.
    presented_subject_types: Mutex<Vec<Option<String>>>,
    down: std::sync::atomic::AtomicBool,
    /// When set, the store reports every stored secret as expired.
    expired: std::sync::atomic::AtomicBool,
}

impl MemoryCredStore {
    fn slot(&self, ctx: &SecurityContext, key: &SecretRef, sharing: SharingMode) -> Slot {
        self.presented_scopes
            .lock()
            .expect("lock")
            .push(ctx.token_scopes().to_vec());
        self.presented_subject_types
            .lock()
            .expect("lock")
            .push(ctx.subject_type().map(ToOwned::to_owned));
        Slot {
            tenant: ctx.subject_tenant_id(),
            owner: ctx.subject_id(),
            reference: key.as_ref().to_owned(),
            sharing: format!("{sharing:?}"),
        }
    }

    /// The token scopes every call so far presented.
    fn presented_scopes(&self) -> Vec<Vec<String>> {
        self.presented_scopes.lock().expect("lock").clone()
    }

    /// The subject type every call so far presented.
    fn presented_subject_types(&self) -> Vec<Option<String>> {
        self.presented_subject_types.lock().expect("lock").clone()
    }

    fn check(&self) -> Result<(), CanonicalError> {
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(CanonicalError::service_unavailable()
                .with_detail("credstore-db-7.internal:5432 refused")
                .create());
        }
        Ok(())
    }

    fn slots(&self) -> Vec<Slot> {
        self.entries.lock().expect("lock").keys().cloned().collect()
    }
}

#[async_trait]
impl CredStoreClientV2 for MemoryCredStore {
    async fn get_record(
        &self,
        _ctx: &SecurityContext,
        _key: &SecretRef,
    ) -> Result<Option<Credential>, CanonicalError> {
        // The gear reads values only; the record read is not part of its path.
        Err(CanonicalError::internal("record read not modelled").create())
    }

    async fn get_secret(
        &self,
        ctx: &SecurityContext,
        key: &SecretRef,
    ) -> Result<Option<Secret>, CanonicalError> {
        self.check()?;
        let slot = self.slot(ctx, key, SharingMode::Private);
        if self.expired.load(std::sync::atomic::Ordering::SeqCst)
            && self.entries.lock().expect("lock").contains_key(&slot)
        {
            return Err(secret_expired());
        }
        Ok(self
            .entries
            .lock()
            .expect("lock")
            .get(&slot)
            .map(|bytes| Secret {
                reference: key.clone(),
                secret_type: "gts.cf.core.credstore.credential.v1~cf.core.credstore.generic.v1~"
                    .to_owned(),
                expires_at: None,
                secret: SecretValue::new(bytes.clone()),
                validator: SecretValidator::Strong(Validator {
                    id: Uuid::new_v4(),
                    version: 1,
                }),
            }))
    }

    async fn get_secret_within(
        &self,
        _ctx: &SecurityContext,
        _key: &SecretRef,
        _bound: TenantId,
    ) -> Result<Option<Secret>, CanonicalError> {
        // The gear reads as the owner, with no owner bound.
        Err(CanonicalError::internal("bounded read not modelled").create())
    }

    async fn put(
        &self,
        ctx: &SecurityContext,
        key: &SecretRef,
        write: CredentialWrite,
        precondition: PutPrecondition,
    ) -> Result<PutOutcome, CanonicalError> {
        self.check()?;
        let slot = self.slot(ctx, key, write.sharing);
        let value = match write.secret {
            SecretWrite::Set(v) => v.as_bytes().to_vec(),
            SecretWrite::Null => Vec::new(),
        };
        let mut entries = self.entries.lock().expect("lock");
        let created = match precondition {
            PutPrecondition::CreateOnly => {
                if write.secret_type.is_none() {
                    return Err(type_required());
                }
                if entries.contains_key(&slot) {
                    return Err(already_exists());
                }
                true
            }
            PutPrecondition::Exists | PutPrecondition::Matches(_) => {
                if !entries.contains_key(&slot) {
                    return Err(precondition_failed());
                }
                false
            }
        };
        entries.insert(slot, value);
        Ok(PutOutcome {
            created,
            validator: Validator {
                id: Uuid::new_v4(),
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
        Err(CanonicalError::internal("patch not modelled").create())
    }

    async fn delete(
        &self,
        ctx: &SecurityContext,
        key: &SecretRef,
        _precondition: WritePrecondition,
    ) -> Result<(), CanonicalError> {
        self.check()?;
        let slot = self.slot(ctx, key, SharingMode::Private);
        self.entries
            .lock()
            .expect("lock")
            .remove(&slot)
            .map(|_| ())
            .ok_or_else(not_found)
    }

    async fn list(
        &self,
        _ctx: &SecurityContext,
        _query: &ODataQuery,
    ) -> Result<Page<Credential>, CanonicalError> {
        Err(CanonicalError::internal("list not modelled").create())
    }

    async fn list_secrets(
        &self,
        _ctx: &SecurityContext,
        _query: &ODataQuery,
    ) -> Result<Page<SecretListItem>, CanonicalError> {
        Err(CanonicalError::internal("list_secrets not modelled").create())
    }
}

fn manager() -> (Arc<MemoryCredStore>, CredStoreSecretManager) {
    let store = Arc::new(MemoryCredStore::default());
    let manager = CredStoreSecretManager::new(Arc::clone(&store) as Arc<dyn CredStoreClientV2>);
    (store, manager)
}

/// Mint and store in one step, as the writer does around its intent row.
async fn store_new(
    manager: &CredStoreSecretManager,
    key: &str,
    tenant: Uuid,
    plaintext: &serde_json::Value,
) -> Result<String, DomainError> {
    let reference = manager.mint_reference(key, tenant);
    manager
        .store_secret(key, tenant, &reference, plaintext)
        .await?;
    Ok(reference)
}

#[tokio::test]
async fn a_secret_is_stored_private_to_the_gear_principal_in_the_target_tenant() {
    let (store, manager) = manager();
    let tenant = Uuid::new_v4();
    let reference = store_new(&manager, KEY, tenant, &json!("hunter2"))
        .await
        .expect("stored");

    // The reference names the pair through a fixed prefix, within the store's
    // alphabet, carries the key only as a name-based UUID, and is unique to
    // this write.
    let prefix = manager.reference_prefix(KEY, tenant);
    assert!(reference.starts_with(&format!("{prefix}-")));
    assert!(prefix.starts_with("cf-settings-"));
    assert!(prefix.ends_with(&tenant.to_string()));
    assert!(SecretRef::new(reference.as_str()).is_ok());
    assert!(!reference.contains("api_token"));
    assert_ne!(
        manager.reference(KEY, tenant),
        manager.reference(KEY, tenant)
    );

    let slots = store.slots();
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].tenant, tenant);
    assert_eq!(slots[0].owner, manager.principal());
    assert_eq!(slots[0].sharing, "Private");
    assert_ne!(manager.principal(), Uuid::nil());

    // Every call presented the first-party scope. Without it the platform's
    // enforcer refuses the call before RBAC is consulted, and the store answers
    // `access denied` while being neither down nor mis-provisioned.
    assert!(
        store
            .presented_scopes()
            .iter()
            .all(|scopes| scopes == &["*".to_owned()]),
        "{:?}",
        store.presented_scopes()
    );
    // And every call named the principal a machine. Omitting the tag passes the
    // scope check and is then denied at the policy decision point, because an
    // unlabelled subject is evaluated as a person and this gear's grant is a
    // service principal's.
    assert!(
        store
            .presented_subject_types()
            .iter()
            .all(|t| t.as_deref() == Some("gts.cf.core.security.subject_service.v1~")),
        "{:?}",
        store.presented_subject_types()
    );

    let plaintext = manager
        .resolve_plaintext(KEY, tenant, &reference)
        .await
        .expect("resolved");
    assert_eq!(plaintext.expose_secret(), "hunter2");
    assert!(
        !format!("{plaintext:?}").contains("hunter2"),
        "the wrapper redacts: {plaintext:?}"
    );
}

#[tokio::test]
async fn a_second_set_creates_a_new_entry_and_leaves_the_first_untouched() {
    let (store, manager) = manager();
    let tenant = Uuid::new_v4();
    let first = store_new(&manager, KEY, tenant, &json!("one"))
        .await
        .expect("stored");
    let second = store_new(&manager, KEY, tenant, &json!("two"))
        .await
        .expect("stored again");
    assert_ne!(first, second);
    assert_eq!(store.slots().len(), 2);
    assert_eq!(
        manager
            .resolve_plaintext(KEY, tenant, &first)
            .await
            .expect("resolved")
            .expose_secret(),
        "one"
    );
    assert_eq!(
        manager
            .resolve_plaintext(KEY, tenant, &second)
            .await
            .expect("resolved")
            .expose_secret(),
        "two"
    );
}

#[tokio::test]
async fn different_tenants_and_keys_get_different_entries() {
    let (store, manager) = manager();
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    store_new(&manager, KEY, a, &json!("a"))
        .await
        .expect("stored");
    store_new(&manager, KEY, b, &json!("b"))
        .await
        .expect("stored");
    store_new(&manager, "other.key~", a, &json!("c"))
        .await
        .expect("stored");
    assert_eq!(store.slots().len(), 3);
    assert_ne!(
        manager.reference_prefix(KEY, a),
        manager.reference_prefix(KEY, b)
    );
    assert_ne!(
        manager.reference_prefix(KEY, a),
        manager.reference_prefix("other.key~", a)
    );
}

#[tokio::test]
async fn a_non_string_plaintext_is_stored_as_its_json_text() {
    let (_store, manager) = manager();
    let tenant = Uuid::new_v4();
    let reference = store_new(&manager, KEY, tenant, &json!({"user": "u", "pass": "p"}))
        .await
        .expect("stored");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            manager
                .resolve_plaintext(KEY, tenant, &reference)
                .await
                .expect("resolved")
                .expose_secret()
        )
        .expect("valid json"),
        json!({"user": "u", "pass": "p"})
    );
}

#[tokio::test]
async fn an_absent_entry_is_not_found_on_the_value_and_a_down_store_is_unavailable() {
    let (store, manager) = manager();
    let tenant = Uuid::new_v4();
    let reference = manager.reference(KEY, tenant);
    let missing = manager
        .resolve_plaintext(KEY, tenant, &reference)
        .await
        .expect_err("absent");
    assert!(
        matches!(missing, DomainError::NotFound { resource } if resource == settings_service_sdk::gts::VALUE_SCHEMA),
        "{missing:?}"
    );

    store.down.store(true, std::sync::atomic::Ordering::SeqCst);
    for err in [
        store_new(&manager, KEY, tenant, &json!("x"))
            .await
            .expect_err("down"),
        manager
            .resolve_plaintext(KEY, tenant, &reference)
            .await
            .expect_err("down"),
        manager
            .delete_secret(KEY, tenant, &reference)
            .await
            .expect_err("down"),
    ] {
        assert!(matches!(err, DomainError::Unavailable { .. }), "{err:?}");
    }
}

#[tokio::test]
async fn an_expired_secret_is_not_revealed_and_never_falls_back() {
    let (store, manager) = manager();
    let tenant = Uuid::new_v4();
    let reference = store_new(&manager, KEY, tenant, &json!("stale"))
        .await
        .expect("stored");
    store
        .expired
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let err = manager
        .resolve_plaintext(KEY, tenant, &reference)
        .await
        .expect_err("expired");
    assert!(
        matches!(err, DomainError::NotFound { resource } if resource == settings_service_sdk::gts::VALUE_SCHEMA),
        "{err:?}"
    );
}

#[tokio::test]
async fn delete_releases_the_entry_and_an_absent_entry_is_already_done() {
    let (store, manager) = manager();
    let tenant = Uuid::new_v4();
    let reference = store_new(&manager, KEY, tenant, &json!("gone soon"))
        .await
        .expect("stored");
    manager
        .delete_secret(KEY, tenant, &reference)
        .await
        .expect("released");
    assert!(store.slots().is_empty());
    manager
        .delete_secret(KEY, tenant, &reference)
        .await
        .expect("already done");
}

#[tokio::test]
async fn another_principal_in_the_same_tenant_reads_nothing_back() {
    // What `private` sharing buys: the entry is keyed by the gear's principal,
    // so a tenant user asking the store directly finds no entry.
    let (store, manager) = manager();
    let tenant = Uuid::new_v4();
    let reference = store_new(&manager, KEY, tenant, &json!("mine"))
        .await
        .expect("stored");
    let user = SecurityContext::builder()
        .subject_id(Uuid::new_v4())
        .subject_tenant_id(tenant)
        .build()
        .expect("context");
    let found = store
        .get_secret(&user, &SecretRef::new(reference).expect("ref"))
        .await
        .expect("asked");
    assert!(found.is_none());
}

#[test]
fn the_store_context_names_the_gear_principal_the_value_s_tenant_and_the_first_party_scope() {
    // What the gear presents, which is the whole of this path's half of the
    // problem: the store's own answer is not this test's to assert.
    let (_store, manager) = manager();
    let tenant = Uuid::new_v4();
    let ctx = CredStoreSecretManager::context(tenant).expect("context");

    assert_eq!(ctx.subject_id(), manager.principal());
    assert_eq!(ctx.subject_tenant_id(), tenant);
    assert_eq!(ctx.token_scopes(), ["*".to_owned()]);
    // Named, not omitted: an omitted type is read as a person, and the grant
    // this gear holds is a service principal's.
    assert_eq!(
        ctx.subject_type(),
        Some("gts.cf.core.security.subject_service.v1~")
    );
}

/// Lost for good, not a store that is down: the caller must not be told to
/// try again.
#[tokio::test]
async fn a_lost_stored_value_is_an_internal_error() {
    let manager = CredStoreSecretManager::new(Arc::new(
        credstore_sdk::test_util::MockCredStoreClient::always_failing(),
    ));
    let tenant = Uuid::new_v4();
    let reference = manager.reference(KEY, tenant);
    let err = manager
        .resolve_plaintext(KEY, tenant, &reference)
        .await
        .expect_err("lost");
    assert!(matches!(err, DomainError::Internal { .. }), "{err:?}");
}

#[tokio::test]
async fn a_down_store_answers_unavailable_without_the_stores_own_text() {
    // The detail of an `Unavailable` reaches the 503 body verbatim, and the
    // platform's contract forbids a dependency's own error text there: it can
    // carry hostnames, DSN fragments, driver messages. The store's text goes to
    // the log; the caller learns which dependency and which operation failed.
    let (store, manager) = manager();
    let tenant = Uuid::new_v4();
    let reference = manager.reference(KEY, tenant);
    store.down.store(true, std::sync::atomic::Ordering::SeqCst);
    let err = manager
        .resolve_plaintext(KEY, tenant, &reference)
        .await
        .expect_err("down");
    let DomainError::Unavailable { detail } = &err else {
        panic!("unavailable: {err:?}");
    };
    assert!(
        !detail.contains("credstore-db-7") && !detail.contains("5432"),
        "the store's own text stays out of the wire detail: {detail}"
    );
    assert!(
        detail.contains("credential store"),
        "names the dependency: {detail}"
    );
    assert!(
        !err.wire_message().contains("5432"),
        "nor through the wire message: {}",
        err.wire_message()
    );
}

// ---- The per-setting gate counts its refusal as an authorization denial.

#[tokio::test]
async fn a_gate_refusal_counts_one_authz_denial_under_read_and_a_permit_counts_none() {
    use crate::domain::ports::SecretResolveGate;
    use crate::test_support::{
        RecordingSecurityMetrics, allowing_enforcer, context_for, denying_enforcer,
    };

    let metrics = Arc::new(RecordingSecurityMetrics::default());
    let caller = context_for(Uuid::new_v4());

    let permit = super::PepSecretGate::new(
        Arc::new(allowing_enforcer()),
        Arc::clone(&metrics) as Arc<dyn crate::domain::ports::SecurityMetrics>,
    );
    permit
        .may_resolve(&caller, Uuid::new_v4())
        .await
        .expect("permitted");
    assert!(metrics.denials().is_empty());

    let refuse = super::PepSecretGate::new(
        Arc::new(denying_enforcer()),
        Arc::clone(&metrics) as Arc<dyn crate::domain::ports::SecurityMetrics>,
    );
    let err = refuse
        .may_resolve(&caller, Uuid::new_v4())
        .await
        .expect_err("refused");
    assert!(matches!(err, DomainError::Unauthorized { .. }), "{err:?}");
    assert_eq!(metrics.denials(), vec![("read", "denied")]);
}

#[tokio::test]
async fn the_gate_asks_read_on_the_value_resource_naming_the_declaration() {
    // What a policy is matched against when the machine path resolves a
    // secret: one question, `read` on the value resource type, naming the
    // declaration whose secret is resolved.
    use crate::domain::ports::SecretResolveGate;
    use crate::test_support::{RecordingPdp, context_for, enforcer_over};

    let pdp = Arc::new(RecordingPdp::default());
    let gate = super::PepSecretGate::new(
        Arc::new(enforcer_over(&pdp)),
        Arc::new(crate::domain::ports::NoMetrics),
    );
    let declaration_id = Uuid::from_u128(0xdec1);
    gate.may_resolve(&context_for(Uuid::new_v4()), declaration_id)
        .await
        .expect("permitted");

    let asked = pdp.take();
    assert_eq!(asked.len(), 1, "one question");
    let request = &asked[0];
    assert_eq!(
        request.resource.resource_type,
        settings_service_sdk::gts::VALUE_SCHEMA
    );
    assert_eq!(request.action.name, "read");
    assert_eq!(request.resource.id, Some(declaration_id));
}
