//! The adapter against a store that behaves like credstore's client: entries
//! keyed by tenant, owner and reference, create-only conflicts, existence
//! preconditions.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use credstore_sdk::{
    CredStoreClientV1, CredStoreError, GetSecretResponse, SecretRef, SecretValue, SharingMode,
    TenantId, WriteOptions, WritePrecondition,
};
use secrecy::ExposeSecret;
use serde_json::json;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::CredStoreSecretManager;
use crate::domain::error::DomainError;
use crate::domain::ports::SecretManager;

const KEY: &str = "gts.cf.core.settings.setting_type.v1~cf.demo.security.api_token.v1~";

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

    fn check(&self) -> Result<(), CredStoreError> {
        if self.down.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(CredStoreError::service_unavailable(
                "credstore-db-7.internal:5432 refused",
            ));
        }
        Ok(())
    }

    fn slots(&self) -> Vec<Slot> {
        self.entries.lock().expect("lock").keys().cloned().collect()
    }
}

#[async_trait]
impl CredStoreClientV1 for MemoryCredStore {
    async fn get(
        &self,
        ctx: &SecurityContext,
        key: &SecretRef,
    ) -> Result<Option<GetSecretResponse>, CredStoreError> {
        self.check()?;
        let slot = self.slot(ctx, key, SharingMode::Private);
        Ok(self
            .entries
            .lock()
            .expect("lock")
            .get(&slot)
            .map(|bytes| GetSecretResponse {
                value: SecretValue::new(bytes.clone()),
                id: Uuid::new_v4(),
                owner_tenant_id: TenantId(slot.tenant),
                sharing: SharingMode::Private,
                is_inherited: false,
                version: 1,
                secret_type: "gts.cf.core.credstore.secret.v1~generic.v1~".to_owned(),
                expires_at: None,
            }))
    }

    async fn put_opts(
        &self,
        ctx: &SecurityContext,
        key: &SecretRef,
        value: SecretValue,
        sharing: SharingMode,
        precondition: WritePrecondition,
        _opts: WriteOptions,
    ) -> Result<(), CredStoreError> {
        self.check()?;
        let slot = self.slot(ctx, key, sharing);
        let mut entries = self.entries.lock().expect("lock");
        if !entries.contains_key(&slot) {
            return Err(CredStoreError::NotFound);
        }
        assert!(matches!(precondition, WritePrecondition::Exists));
        entries.insert(slot, value.as_bytes().to_vec());
        Ok(())
    }

    async fn create_opts(
        &self,
        ctx: &SecurityContext,
        key: &SecretRef,
        value: SecretValue,
        sharing: SharingMode,
        _opts: WriteOptions,
    ) -> Result<(), CredStoreError> {
        self.check()?;
        let slot = self.slot(ctx, key, sharing);
        let mut entries = self.entries.lock().expect("lock");
        if entries.contains_key(&slot) {
            return Err(CredStoreError::Conflict);
        }
        entries.insert(slot, value.as_bytes().to_vec());
        Ok(())
    }

    async fn delete(
        &self,
        ctx: &SecurityContext,
        key: &SecretRef,
        _precondition: WritePrecondition,
    ) -> Result<(), CredStoreError> {
        self.check()?;
        let slot = self.slot(ctx, key, SharingMode::Private);
        self.entries
            .lock()
            .expect("lock")
            .remove(&slot)
            .map(|_| ())
            .ok_or(CredStoreError::NotFound)
    }
}

fn manager() -> (Arc<MemoryCredStore>, CredStoreSecretManager) {
    let store = Arc::new(MemoryCredStore::default());
    let manager = CredStoreSecretManager::new(Arc::clone(&store) as Arc<dyn CredStoreClientV1>);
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
        .get(&user, &SecretRef::new(reference).expect("ref"))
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
