//! The coordinator: what survives a concurrent writer, what a batch does with
//! one step-up verification, what a clone copies, and what the impact walk
//! counts.
//!
//! The database here is `SQLite` on one connection, so two transactions never
//! actually overlap: they run in the order the test writes them. That is
//! enough, and it is the point — the guard is not a lock held across the
//! request but the tag compared inside the same transaction that writes, so a
//! second writer holding a tag the first invalidated is refused whether the
//! two overlapped in time or merely in intent.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use secrecy::SecretString;
use serde_json::json;
use time::{Duration, OffsetDateTime};
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use super::{BATCH_LIMIT, BatchChange, RefusedEntry, WriteCoordinator};
use crate::api::rest::value_dto::rejection_code;
use crate::audit::{AuditOperation, AuditValue, StoredAuditRecord};
use crate::domain::category::DomainVisibility;
use crate::domain::coherence::testing::{RecordingGateway, publisher as coherence_hook};
use crate::domain::declaration::{DeclarationRepository, DeclarationStatus};
use crate::domain::error::DomainError;
use crate::domain::ports::StepUpOperation;
use crate::domain::resolution::{ScopeTarget, scope_class};
use crate::domain::secrets::pending::{
    PENDING_SECRET_TTL, PendingSecret, PendingSecretDraft, PendingSecretRepository,
};
use crate::domain::stepup::{StepUpRefusal, StepUpVerifier, USER_SUBJECT_TYPE};
use crate::domain::value::ValueRepository;
use crate::domain::writes::{Change, ValueWriter, WriteActor};
use crate::field;
use crate::infra::storage::declaration_repo::DeclarationRepo;
use crate::infra::storage::pending_secret_repo::PendingSecretRepo;
use crate::infra::storage::value_repo::ValueRepo;
use crate::infra::type_validator::GtsTypeValidator;
use crate::infra::value_writes::SWEEP_LIMIT;
use crate::test_support::{
    BOOL, FixedStepUp, RecordingPublisher, RecordingSecrets, RecordingWriteMetrics,
    ResolutionHarness, SECRET, resolution_catalogue,
};

struct Harness {
    base: ResolutionHarness,
    coordinator: WriteCoordinator,
    published: Arc<RecordingPublisher>,
    secrets: Arc<RecordingSecrets>,
    metrics: Arc<RecordingWriteMetrics>,
    security: Arc<crate::test_support::RecordingSecurityMetrics>,
}

impl Harness {
    async fn new() -> Self {
        Self::with_step_up(Arc::new(FixedStepUp::refusing(
            StepUpRefusal::NotConfigured,
        )))
        .await
    }

    async fn with_step_up(step_up: Arc<dyn StepUpVerifier>) -> Self {
        Self::build(step_up, |_, secrets| secrets, None).await
    }

    /// A harness whose Secret Manager is the one `wrap` builds around the
    /// recording store; the recording store stays the one the assertions read.
    async fn with_store(
        step_up: Arc<dyn StepUpVerifier>,
        wrap: impl FnOnce(
            &ResolutionHarness,
            Arc<RecordingSecrets>,
        ) -> Arc<dyn crate::domain::ports::SecretManager>,
    ) -> Self {
        Self::build(step_up, wrap, None).await
    }

    /// A harness whose requests end through the cache broadcast hook.
    async fn with_gateway(
        gateway: &Arc<RecordingGateway>,
    ) -> (
        Self,
        Arc<crate::domain::coherence::testing::CountingMetrics>,
    ) {
        let (hook, metrics) = coherence_hook(gateway);
        let h = Self::build(
            Arc::new(FixedStepUp::refusing(StepUpRefusal::NotConfigured)),
            |_, secrets| secrets,
            Some(hook),
        )
        .await;
        (h, metrics)
    }

    async fn build(
        step_up: Arc<dyn StepUpVerifier>,
        wrap: impl FnOnce(
            &ResolutionHarness,
            Arc<RecordingSecrets>,
        ) -> Arc<dyn crate::domain::ports::SecretManager>,
        hook: Option<Arc<crate::domain::coherence::CoherencePublisher>>,
    ) -> Self {
        let base = ResolutionHarness::new().await;
        let published = Arc::new(RecordingPublisher::default());
        let secrets = Arc::new(RecordingSecrets::default());
        let manager = wrap(&base, Arc::clone(&secrets));
        let metrics = Arc::new(RecordingWriteMetrics::default());
        let security = Arc::new(crate::test_support::RecordingSecurityMetrics::default());
        let writer = Arc::new(ValueWriter::new(
            ValueRepo,
            Arc::clone(&base.resolver),
            Arc::new(GtsTypeValidator::new(resolution_catalogue())),
            crate::infra::storage::audit_store::AuditStore::default(),
            step_up,
            manager,
            PendingSecretRepo,
            Arc::clone(&published) as Arc<dyn crate::domain::ports::ChangePublisher>,
            Arc::clone(&metrics) as Arc<dyn crate::domain::ports::WriteMetrics>,
        ));
        let mut coordinator = WriteCoordinator::new(
            Arc::clone(&base.db),
            writer,
            crate::infra::storage::audit_store::AuditStore::new(
                Arc::clone(&security) as Arc<dyn crate::domain::ports::SecurityMetrics>
            ),
        );
        if let Some(hook) = hook {
            coordinator = coordinator.with_coherence(hook);
        }
        Self {
            base,
            coordinator,
            published,
            secrets,
            metrics,
            security,
        }
    }

    /// A secret-trait declaration that keeps requiring step-up, as declared.
    async fn declare_secret(&self, name: &str) -> Uuid {
        self.base
            .declare_typed(name, scope_class::CASCADING, json!(""), SECRET, "secret")
            .await
    }

    async fn stage(
        &self,
        actor: &WriteActor,
        name: &str,
        tenant: Option<Uuid>,
        value: serde_json::Value,
    ) -> Result<PendingSecret, DomainError> {
        self.coordinator
            .stage_secret(actor, &self.base.key(name), tenant, value)
            .await
    }

    async fn pending(&self, id: Uuid) -> Option<PendingSecret> {
        let conn = self.base.db.conn().expect("connection");
        PendingSecretRepo
            .find(&conn, &AccessScope::allow_all(), id)
            .await
            .expect("lookup")
    }

    /// Every pending row, whatever its expiry.
    async fn all_pending(&self) -> Vec<PendingSecret> {
        let conn = self.base.db.conn().expect("connection");
        PendingSecretRepo
            .list_expired(
                &conn,
                &AccessScope::allow_all(),
                OffsetDateTime::now_utc() + Duration::days(1),
                1_000,
            )
            .await
            .expect("listing")
    }

    /// A row as a stage would have left it, with the expiry the test chooses.
    async fn insert_pending(
        &self,
        declaration_id: Uuid,
        tenant_id: Uuid,
        subject: &str,
        secret_ref: &str,
        expires_at: OffsetDateTime,
    ) -> PendingSecret {
        let conn = self.base.db.conn().expect("connection");
        self.secrets.seed(secret_ref, "staged-plaintext");
        PendingSecretRepo
            .insert(
                &conn,
                &AccessScope::allow_all(),
                PendingSecretDraft {
                    declaration_id,
                    tenant_id,
                    subject_id: subject.to_owned(),
                    secret_ref: secret_ref.to_owned(),
                    expires_at,
                },
            )
            .await
            .expect("pending row")
    }

    fn stores(&self) -> usize {
        self.secrets.stores.load(Ordering::SeqCst)
    }

    fn deleted(&self) -> Vec<String> {
        self.secrets.deleted.lock().expect("lock").clone()
    }

    /// A declaration a caller may write without step-up.
    async fn declare(&self, name: &str, class: &str) -> Uuid {
        let id = self
            .base
            .declare_typed(name, class, json!(false), BOOL, "public")
            .await;
        self.clear_step_up(id).await;
        id
    }

    async fn clear_step_up(&self, id: Uuid) {
        self.clear_step_up_as(id, "public").await;
    }

    /// The classification must keep matching the value type's trait, or the
    /// schema's own check refuses the update.
    async fn clear_step_up_as(&self, id: Uuid, classification: &str) {
        use crate::domain::declaration::DeclarationMetadata;
        let conn = self.base.db.conn().expect("connection");
        DeclarationRepo
            .update_metadata(
                &conn,
                &AccessScope::allow_all(),
                id,
                DeclarationMetadata {
                    mode: "standard".to_owned(),
                    display_name: None,
                    description: None,
                    domain_affinity: None,
                    licence_feature: None,
                    data_classification: classification.to_owned(),
                    requires_step_up: false,
                    anonymous_exposable: false,
                },
                None,
                true,
            )
            .await
            .expect("metadata");
    }

    /// Bind a declaration to an administrative domain, still writable without
    /// step-up.
    async fn bind_domain(&self, id: Uuid, domain: &str) {
        use crate::domain::declaration::DeclarationMetadata;
        let conn = self.base.db.conn().expect("connection");
        DeclarationRepo
            .update_metadata(
                &conn,
                &AccessScope::allow_all(),
                id,
                DeclarationMetadata {
                    mode: "standard".to_owned(),
                    display_name: None,
                    description: None,
                    domain_affinity: Some(domain.to_owned()),
                    licence_feature: None,
                    data_classification: "public".to_owned(),
                    requires_step_up: false,
                    anonymous_exposable: false,
                },
                None,
                true,
            )
            .await
            .expect("metadata");
    }

    async fn set(
        &self,
        actor: &WriteActor,
        name: &str,
        tenant: Option<Uuid>,
        value: serde_json::Value,
        if_match: Option<&str>,
    ) -> Result<crate::domain::writes::Committed, DomainError> {
        self.coordinator
            .change(
                actor,
                &self.base.key(name),
                tenant,
                Change::Set(value),
                if_match,
                StepUpOperation::Set,
            )
            .await
    }

    async fn rows(&self, declaration_id: Uuid) -> Vec<crate::domain::value::StoredValue> {
        let conn = self.base.db.conn().expect("connection");
        ValueRepo
            .find_all(&conn, &AccessScope::allow_all(), declaration_id)
            .await
            .expect("lookup")
    }

    /// The audit records stored for one key at the root, newest first.
    async fn history_records(&self, name: &str) -> Vec<StoredAuditRecord> {
        let conn = self.base.db.conn().expect("connection");
        let key = self.base.key(name);
        crate::infra::storage::audit_store::AuditStore::history(
            &conn,
            &AccessScope::allow_all(),
            key.as_str(),
            self.base.tree.root,
            &toolkit_odata::ODataQuery::default(),
        )
        .await
        .expect("history")
        .items
    }

    /// The operations recorded for one key, newest first.
    async fn history(&self, name: &str) -> Vec<String> {
        self.history_records(name)
            .await
            .into_iter()
            .map(|r| r.operation.as_str().to_owned())
            .collect()
    }
}

fn pending_value(pending: &PendingSecret) -> serde_json::Value {
    json!({ "pending_id": pending.id.to_string() })
}

fn one_change(
    key: settings_service_sdk::SettingKey,
    tenant: Option<Uuid>,
    value: serde_json::Value,
) -> Vec<BatchChange> {
    vec![BatchChange {
        key,
        tenant,
        op: None,
        value: Some(value),
        if_match: Some("absent".to_owned()),
    }]
}

fn is_invalid_pending(err: &DomainError) -> bool {
    rejection_code(err) == "invalid"
        && matches!(err, DomainError::Validation { code, .. } if *code == field::PENDING_SECRET_INVALID)
}

fn actor(tenant: Uuid) -> WriteActor {
    WriteActor {
        ctx: SecurityContext::builder()
            .subject_id(Uuid::new_v4())
            .subject_tenant_id(tenant)
            .subject_type(USER_SUBJECT_TYPE)
            .build()
            .expect("context"),
        request_id: "req".to_owned(),
        step_up_token: Some(SecretString::from("token".to_owned())),
        visibility: crate::domain::category::DomainVisibility::Unrestricted,
    }
}

#[tokio::test]
async fn of_several_sets_presenting_one_tag_exactly_one_commits_and_leaves_one_record() {
    let h = Harness::new().await;
    let d = h.declare("flag", scope_class::CASCADING).await;
    let root = h.base.tree.root;

    // A stored value, and the tag every writer below reads before writing.
    let first = h
        .set(&actor(root), "flag", None, json!(true), Some("absent"))
        .await
        .expect("the first write");
    let shared_tag = first.etag.clone();

    // Four writers race on that tag. The first to commit invalidates it, so
    // the rest are refused and store nothing.
    let mut committed = 0;
    let mut refused = 0;
    for i in 0..4 {
        match h
            .set(
                &actor(root),
                "flag",
                None,
                json!(i % 2 == 0),
                Some(&shared_tag),
            )
            .await
        {
            Ok(_) => committed += 1,
            Err(DomainError::PreconditionFailed { .. }) => refused += 1,
            Err(other) => panic!("{other:?}"),
        }
    }
    assert_eq!(committed, 1, "exactly one of the four commits");
    assert_eq!(refused, 3);

    // One row, and one record per change that actually landed: the first write
    // and the one winner, and nothing for the three refusals.
    assert_eq!(h.rows(d).await.len(), 1);
    assert_eq!(h.history("flag").await, vec!["change", "create"]);
}

#[tokio::test]
async fn two_first_writes_at_an_empty_scope_leave_exactly_one_row() {
    let h = Harness::new().await;
    let d = h.declare("flag", scope_class::CASCADING).await;
    let tenant = h.base.tree.a;

    // Both writers know only that no row exists, so both present the
    // absent-state tag. The second finds the row the first created.
    let first = h
        .set(
            &actor(tenant),
            "flag",
            Some(tenant),
            json!(true),
            Some("absent"),
        )
        .await;
    let second = h
        .set(
            &actor(tenant),
            "flag",
            Some(tenant),
            json!(false),
            Some("absent"),
        )
        .await;
    assert!(first.is_ok(), "{first:?}");
    assert!(
        matches!(second, Err(DomainError::PreconditionFailed { .. })),
        "{second:?}"
    );
    let rows = h.rows(d).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].value, Some(json!(true)));
}

#[tokio::test]
async fn a_batch_verifies_step_up_once_and_a_refusal_stores_nothing() {
    // Every declaration in the batch requires step-up; the verifier accepts.
    let h = Harness::with_step_up(Arc::new(FixedStepUp::verified())).await;
    let one = h
        .base
        .declare_typed("one", scope_class::CASCADING, json!(false), BOOL, "public")
        .await;
    let two = h
        .base
        .declare_typed("two", scope_class::CASCADING, json!(false), BOOL, "public")
        .await;
    let root = h.base.tree.root;

    let changes = vec![
        BatchChange {
            key: h.base.key("one"),
            tenant: None,
            op: None,
            value: Some(json!(true)),
            if_match: Some("absent".to_owned()),
        },
        BatchChange {
            key: h.base.key("two"),
            tenant: None,
            op: None,
            value: Some(json!(true)),
            if_match: Some("absent".to_owned()),
        },
    ];
    let outcome = h
        .coordinator
        .batch(&actor(root), changes.clone())
        .await
        .expect("the batch runs");
    assert_eq!(outcome.results.len(), 2);
    assert!(outcome.results.iter().all(Result::is_ok));
    assert_eq!(h.rows(one).await.len(), 1);
    assert_eq!(h.rows(two).await.len(), 1);

    // The same batch against a verifier that refuses: one verification, one
    // refusal, and neither change stored.
    let refusing =
        Harness::with_step_up(Arc::new(FixedStepUp::refusing(StepUpRefusal::Missing))).await;
    let one = refusing
        .base
        .declare_typed("one", scope_class::CASCADING, json!(false), BOOL, "public")
        .await;
    let two = refusing
        .base
        .declare_typed("two", scope_class::CASCADING, json!(false), BOOL, "public")
        .await;
    let changes = vec![
        BatchChange {
            key: refusing.base.key("one"),
            tenant: None,
            op: None,
            value: Some(json!(true)),
            if_match: Some("absent".to_owned()),
        },
        BatchChange {
            key: refusing.base.key("two"),
            tenant: None,
            op: None,
            value: Some(json!(true)),
            if_match: Some("absent".to_owned()),
        },
    ];
    let refused = refusing
        .coordinator
        .batch(&actor(refusing.base.tree.root), changes)
        .await;
    assert!(
        matches!(refused, Err(DomainError::StepUpRequired { .. })),
        "{refused:?}"
    );
    assert!(refusing.rows(one).await.is_empty());
    assert!(refusing.rows(two).await.is_empty());
}

/// A caller labelled as the test says — or not labelled at all.
fn actor_labelled(tenant: Uuid, subject_type: Option<&str>) -> WriteActor {
    let mut ctx = SecurityContext::builder()
        .subject_id(Uuid::new_v4())
        .subject_tenant_id(tenant);
    if let Some(label) = subject_type {
        ctx = ctx.subject_type(label);
    }
    WriteActor {
        ctx: ctx.build().expect("context"),
        request_id: "req".to_owned(),
        step_up_token: Some(SecretString::from("token".to_owned())),
        visibility: crate::domain::category::DomainVisibility::Unrestricted,
    }
}

#[tokio::test]
async fn a_batch_recognises_a_person_labelled_user_and_refuses_the_unlabelled() {
    // The batch decides interactivity once for the request, at its own call
    // site: Keycloak's bare `user` is a person and reaches the verifier; no
    // label is a service principal and is denied before it.
    let h = Harness::with_step_up(Arc::new(FixedStepUp::refusing(StepUpRefusal::Missing))).await;
    h.base
        .declare_typed(
            "guarded",
            scope_class::CASCADING,
            json!(false),
            BOOL,
            "public",
        )
        .await;
    let root = h.base.tree.root;
    let changes = one_change(h.base.key("guarded"), None, json!(true));
    let refused = h
        .coordinator
        .batch(&actor_labelled(root, Some("user")), changes.clone())
        .await;
    assert!(
        matches!(
            refused,
            Err(DomainError::StepUpRequired {
                reason: "missing",
                ..
            })
        ),
        "{refused:?}"
    );
    let denied = h
        .coordinator
        .batch(&actor_labelled(root, None), changes)
        .await;
    assert!(
        matches!(denied, Err(DomainError::Unauthorized { .. })),
        "{denied:?}"
    );

    // With a verifier that accepts, the `user`-labelled caller's batch commits.
    let ok = Harness::with_step_up(Arc::new(FixedStepUp::verified())).await;
    let d = ok
        .base
        .declare_typed(
            "guarded",
            scope_class::CASCADING,
            json!(false),
            BOOL,
            "public",
        )
        .await;
    let outcome = ok
        .coordinator
        .batch(
            &actor_labelled(ok.base.tree.root, Some("user")),
            one_change(ok.base.key("guarded"), None, json!(true)),
        )
        .await
        .expect("the batch runs");
    assert!(outcome.results[0].is_ok(), "{:?}", outcome.results[0]);
    assert_eq!(ok.rows(d).await.len(), 1);
}

#[tokio::test]
async fn a_batch_of_more_than_the_limit_is_refused_before_anything_is_written() {
    let h = Harness::new().await;
    let d = h.declare("flag", scope_class::CASCADING).await;
    let changes: Vec<BatchChange> = (0..=BATCH_LIMIT)
        .map(|_| BatchChange {
            key: h.base.key("flag"),
            tenant: None,
            op: None,
            value: Some(json!(true)),
            if_match: Some("absent".to_owned()),
        })
        .collect();
    let refused = h.coordinator.batch(&actor(h.base.tree.root), changes).await;
    assert!(
        matches!(&refused, Err(DomainError::Validation { field, .. }) if field == "changes"),
        "{refused:?}"
    );
    assert!(h.rows(d).await.is_empty());
}

/// One batch entry, with the operation and value spelled out.
fn entry(
    key: settings_service_sdk::SettingKey,
    op: Option<&str>,
    value: Option<serde_json::Value>,
    if_match: &str,
) -> BatchChange {
    BatchChange {
        key,
        tenant: None,
        op: op.map(ToOwned::to_owned),
        value,
        if_match: Some(if_match.to_owned()),
    }
}

/// A verifier that counts how often the coordinator asked it.
struct CountingStepUp {
    inner: FixedStepUp,
    calls: std::sync::atomic::AtomicUsize,
}

impl CountingStepUp {
    fn verified() -> Arc<Self> {
        Arc::new(Self {
            inner: FixedStepUp::verified(),
            calls: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn refusing() -> Arc<Self> {
        Arc::new(Self {
            inner: FixedStepUp::refusing(StepUpRefusal::Missing),
            calls: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl StepUpVerifier for CountingStepUp {
    async fn verify(
        &self,
        token: Option<&str>,
        subject: &crate::domain::stepup::StepUpSubject,
    ) -> Result<(), StepUpRefusal> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.verify(token, subject).await
    }

    fn requirement(&self) -> &crate::domain::stepup::StepUpRequirement {
        self.inner.requirement()
    }
}

#[tokio::test]
async fn a_batch_mixing_a_set_and_a_revert_commits_both_under_one_change_set() {
    // What the settings page presses Apply on: some rows edited, some reverted,
    // one request. Both reach the store through the same writer, so the change
    // set covers the whole press and the journal records one entry per row.
    let h = Harness::new().await;
    let edited = h.declare("edited", scope_class::CASCADING).await;
    let reverted = h.declare("reverted", scope_class::CASCADING).await;
    let root = h.base.tree.root;
    let actor = actor(root);

    let existing = h
        .set(&actor, "reverted", None, json!(true), Some("absent"))
        .await
        .expect("the row to revert");

    let outcome = h
        .coordinator
        .batch(
            &actor,
            vec![
                entry(h.base.key("edited"), None, Some(json!(true)), "absent"),
                entry(h.base.key("reverted"), Some("revert"), None, &existing.etag),
            ],
        )
        .await
        .expect("the batch runs");

    let committed: Vec<_> = outcome
        .results
        .iter()
        .map(|r| r.as_ref().expect("committed"))
        .collect();
    assert_eq!(committed.len(), 2);
    assert_eq!(committed[0].operation, AuditOperation::Create);
    assert_eq!(committed[1].operation, AuditOperation::Revert);
    // One press, one change set — the whole point of carrying the revert here.
    assert!(
        committed
            .iter()
            .all(|c| c.change_set_id == outcome.change_set_id),
        "every entry belongs to the batch's change set"
    );

    assert_eq!(h.rows(edited).await.len(), 1);
    assert!(
        h.rows(reverted).await.is_empty(),
        "the revert cleared the scope's own row"
    );
    assert_eq!(h.history("edited").await, vec!["create"]);
    assert_eq!(h.history("reverted").await, vec!["revert", "create"]);
    let records = h.history_records("reverted").await;
    assert_eq!(records[0].change_set_id, Some(outcome.change_set_id));
}

#[tokio::test]
async fn an_absent_op_and_an_explicit_set_are_the_same_change() {
    // The default exists so that a client written before the field keeps
    // working; it must not be a second code path.
    let h = Harness::new().await;
    let implicit = h.declare("implicit", scope_class::CASCADING).await;
    let explicit = h.declare("explicit", scope_class::CASCADING).await;

    let outcome = h
        .coordinator
        .batch(
            &actor(h.base.tree.root),
            vec![
                entry(h.base.key("implicit"), None, Some(json!(true)), "absent"),
                entry(
                    h.base.key("explicit"),
                    Some("set"),
                    Some(json!(true)),
                    "absent",
                ),
            ],
        )
        .await
        .expect("the batch runs");

    let one = outcome.results[0].as_ref().expect("committed");
    let two = outcome.results[1].as_ref().expect("committed");
    assert_eq!(one.operation, two.operation);
    assert_eq!(one.new_value, two.new_value);
    assert_eq!(h.rows(implicit).await.len(), 1);
    assert_eq!(h.rows(explicit).await.len(), 1);
}

#[tokio::test]
async fn an_entry_whose_value_contradicts_its_op_is_invalid_and_the_rest_commits() {
    // Three ways to name a change that cannot be carried out, each refusing one
    // entry: a revert that brought a value, a set that brought none, and a word
    // that is not an operation at all.
    let h = Harness::new().await;
    let good = h.declare("good", scope_class::CASCADING).await;
    let d = h.declare("bad", scope_class::CASCADING).await;
    let actor = actor(h.base.tree.root);
    let existing = h
        .set(&actor, "bad", None, json!(true), Some("absent"))
        .await
        .expect("a row to aim at");

    let outcome = h
        .coordinator
        .batch(
            &actor,
            vec![
                entry(
                    h.base.key("bad"),
                    Some("revert"),
                    Some(json!(false)),
                    &existing.etag,
                ),
                entry(h.base.key("bad"), Some("set"), None, &existing.etag),
                entry(h.base.key("bad"), Some("remove"), None, &existing.etag),
                entry(h.base.key("good"), None, Some(json!(true)), "absent"),
            ],
        )
        .await
        .expect("the batch runs");

    for (i, result) in outcome.results.iter().take(3).enumerate() {
        let err = result.as_ref().expect_err("refused");
        assert_eq!(rejection_code(err), "invalid", "entry {i}: {err:?}");
    }
    assert!(outcome.results[3].is_ok(), "{:?}", outcome.results[3]);

    // Nothing the three refusals named was touched, and the good entry stands.
    assert_eq!(h.rows(d).await.len(), 1);
    assert_eq!(h.rows(d).await[0].value, Some(json!(true)));
    assert_eq!(h.rows(good).await.len(), 1);
}

#[tokio::test]
async fn a_declaration_outside_the_callers_domain_is_absent_to_its_writes() {
    // The read answers 404 for a declaration outside the caller's
    // administrative domain; a write must answer the same, whatever its
    // entry point, and store nothing — or it would both disclose and change
    // what the read hides.
    let h = Harness::new().await;
    let d = h.declare("flag", scope_class::CASCADING).await;
    h.bind_domain(d, "infrastructure").await;
    let root = h.base.tree.root;
    let within = |domain: &str| WriteActor {
        visibility: DomainVisibility::Restricted(vec![domain.to_owned()]),
        ..actor(root)
    };
    let outside = within("commercial");
    let is_absent = |err: &DomainError| {
        matches!(
            err,
            DomainError::NotFound {
                resource: "declaration"
            }
        )
    };

    let err = h
        .set(&outside, "flag", None, json!(true), Some("absent"))
        .await
        .expect_err("a set");
    assert!(is_absent(&err), "{err:?}");
    let err = h
        .coordinator
        .validate(
            &outside,
            &h.base.key("flag"),
            None,
            &json!(true),
            crate::domain::writes::ImpactPage::Of(None),
        )
        .await
        .expect_err("a validate");
    assert!(is_absent(&err), "{err:?}");
    let err = h
        .coordinator
        .clone_value(
            &outside,
            &h.base.key("flag"),
            Some(root),
            Some(h.base.tree.a),
            Some("absent"),
        )
        .await
        .expect_err("a clone");
    assert!(is_absent(&err), "{err:?}");
    let batch = h
        .coordinator
        .batch(
            &outside,
            vec![entry(h.base.key("flag"), None, Some(json!(true)), "absent")],
        )
        .await
        .expect("the batch runs");
    let err = batch.results[0].as_ref().expect_err("the entry");
    assert_eq!(rejection_code(err), "not_found", "{err:?}");
    assert!(h.rows(d).await.is_empty(), "nothing stored");

    h.set(
        &within("infrastructure"),
        "flag",
        None,
        json!(true),
        Some("absent"),
    )
    .await
    .expect("inside the domain");
}

#[tokio::test]
async fn a_revert_of_a_scope_with_no_override_is_not_found_alone() {
    // The single endpoint answers 404 here. Inside a batch that is one entry's
    // rejection, in a code the vocabulary already carries.
    let h = Harness::new().await;
    let bare = h.declare("bare", scope_class::CASCADING).await;
    let other = h.declare("other", scope_class::CASCADING).await;

    let outcome = h
        .coordinator
        .batch(
            &actor(h.base.tree.root),
            vec![
                entry(h.base.key("bare"), Some("revert"), None, "absent"),
                entry(h.base.key("other"), None, Some(json!(true)), "absent"),
            ],
        )
        .await
        .expect("the batch runs");

    let err = outcome.results[0].as_ref().expect_err("refused");
    assert_eq!(rejection_code(err), "not_found", "{err:?}");
    assert!(outcome.results[1].is_ok(), "{:?}", outcome.results[1]);
    assert!(h.rows(bare).await.is_empty());
    assert_eq!(h.rows(other).await.len(), 1);
}

#[tokio::test]
async fn a_stale_tag_on_a_revert_entry_rejects_that_entry_and_keeps_its_row() {
    // A revert presents the tag of the row it clears, and is guarded by it
    // exactly as a set is.
    let h = Harness::new().await;
    let d = h.declare("flag", scope_class::CASCADING).await;
    let actor = actor(h.base.tree.root);
    h.set(&actor, "flag", None, json!(true), Some("absent"))
        .await
        .expect("the row");

    let outcome = h
        .coordinator
        .batch(
            &actor,
            vec![entry(h.base.key("flag"), Some("revert"), None, "moved")],
        )
        .await
        .expect("the batch runs");

    let err = outcome.results[0].as_ref().expect_err("refused");
    assert_eq!(rejection_code(err), "stale", "{err:?}");
    assert_eq!(
        h.rows(d).await.len(),
        1,
        "the row a stale tag aimed at stays"
    );
}

#[tokio::test]
async fn a_batch_of_step_up_gated_reverts_asks_for_one_assertion() {
    // Step-up is a property of the request, not of the operation: several
    // gated reverts cost the administrator one re-authentication, as several
    // gated sets already do.
    let verifier = CountingStepUp::verified();
    let h = Harness::with_step_up(Arc::clone(&verifier) as Arc<dyn StepUpVerifier>).await;
    let one = h
        .base
        .declare_typed("one", scope_class::CASCADING, json!(false), BOOL, "public")
        .await;
    let two = h
        .base
        .declare_typed("two", scope_class::CASCADING, json!(false), BOOL, "public")
        .await;
    let actor = actor(h.base.tree.root);
    let first = h
        .set(&actor, "one", None, json!(true), Some("absent"))
        .await
        .expect("a row");
    let second = h
        .set(&actor, "two", None, json!(true), Some("absent"))
        .await
        .expect("a row");
    let before = verifier.calls();

    let outcome = h
        .coordinator
        .batch(
            &actor,
            vec![
                entry(h.base.key("one"), Some("revert"), None, &first.etag),
                entry(h.base.key("two"), Some("revert"), None, &second.etag),
            ],
        )
        .await
        .expect("the batch runs");

    assert!(outcome.results.iter().all(Result::is_ok), "{outcome:?}");
    assert_eq!(
        verifier.calls() - before,
        1,
        "one assertion for the whole batch, not one per revert"
    );
    assert!(h.rows(one).await.is_empty());
    assert!(h.rows(two).await.is_empty());
}

#[tokio::test]
async fn a_clone_copies_the_source_s_effective_value_and_keeps_no_link() {
    let h = Harness::new().await;
    let d = h.declare("flag", scope_class::CASCADING).await;
    let t = &h.base.tree;

    // The source scope holds `true`; the target holds nothing.
    h.set(
        &actor(t.root),
        "flag",
        Some(t.a),
        json!(true),
        Some("absent"),
    )
    .await
    .expect("source");

    let cloned = h
        .coordinator
        .clone_value(
            &actor(t.root),
            &h.base.key("flag"),
            Some(t.a),
            Some(t.c),
            Some("absent"),
        )
        .await
        .expect("cloned");
    assert_eq!(cloned.new_value, Some(json!(true)));
    assert_eq!(cloned.tenant_id, t.c);

    // No continuing link: changing the source leaves the target where it was.
    let source_rows = h.rows(d).await;
    let source_tag = source_rows
        .iter()
        .find(|r| r.tenant_id == t.a)
        .map(|r| r.last_change_at.unix_timestamp_nanos().to_string())
        .expect("the source row");
    h.set(
        &actor(t.root),
        "flag",
        Some(t.a),
        json!(false),
        Some(&source_tag),
    )
    .await
    .expect("source changed");
    let target = h
        .rows(d)
        .await
        .into_iter()
        .find(|r| r.tenant_id == t.c)
        .expect("the target row");
    assert_eq!(target.value, Some(json!(true)), "the copy stands alone");
}

#[tokio::test]
async fn a_clone_of_a_secret_setting_is_refused_as_not_cloneable() {
    let h = Harness::new().await;
    let d = h
        .base
        .declare_typed(
            "api_token",
            scope_class::CASCADING,
            json!(""),
            crate::test_support::SECRET,
            "secret",
        )
        .await;
    h.clear_step_up_as(d, "secret").await;
    let t = &h.base.tree;
    let refused = h
        .coordinator
        .clone_value(
            &actor(t.root),
            &h.base.key("api_token"),
            Some(t.a),
            Some(t.c),
            Some("absent"),
        )
        .await;
    assert!(
        matches!(&refused, Err(DomainError::Validation { code, .. })
            if *code == crate::field::SECRET_NOT_CLONEABLE),
        "{refused:?}"
    );
}

#[tokio::test]
async fn a_clone_from_a_scope_outside_the_caller_s_subtree_is_refused() {
    let h = Harness::new().await;
    h.declare("flag", scope_class::CASCADING).await;
    let t = &h.base.tree;
    // `c` is a sibling of `a`: an administrator at `c` may read neither `a`'s
    // scope nor write from it.
    let refused = h
        .coordinator
        .clone_value(
            &actor(t.c),
            &h.base.key("flag"),
            Some(t.a),
            Some(t.c),
            Some("absent"),
        )
        .await;
    assert!(
        matches!(refused, Err(DomainError::Unauthorized { .. })),
        "{refused:?}"
    );
    // Refused before the target is gated, the clone is still a rejected
    // write of its type, published at the target asked for.
    assert_eq!(h.metrics.writes(), vec!["rejected"]);
    assert_eq!(h.metrics.changes(), vec![("clone", "rejected")]);
    assert_eq!(failed_at(&h), vec![t.c], "{:?}", h.published.events.lock());
}

#[tokio::test]
async fn a_clone_whose_source_cannot_be_read_is_a_rejected_clone() {
    // The source scope is the caller's to read, but its chain cannot be
    // walked: the clone fails after both gates and before the copy, and
    // counts and publishes like a clone refused at either gate.
    let h = Harness::new().await;
    h.declare("flag", scope_class::CASCADING).await;
    let t = &h.base.tree;
    // The gates need no chain walk for a root caller; the source read does.
    h.base.hierarchy.set_unavailable(true);
    let refused = h
        .coordinator
        .clone_value(
            &actor(t.root),
            &h.base.key("flag"),
            Some(t.a),
            Some(t.c),
            Some("absent"),
        )
        .await;
    assert!(
        matches!(refused, Err(DomainError::Unavailable { .. })),
        "{refused:?}"
    );
    assert_eq!(h.metrics.writes(), vec!["rejected"]);
    assert_eq!(h.metrics.changes(), vec![("clone", "rejected")]);
    assert_eq!(failed_at(&h), vec![t.c], "{:?}", h.published.events.lock());
}

/// The scopes the harness published a change failure at, in order.
fn failed_at(h: &Harness) -> Vec<Uuid> {
    h.published
        .events
        .lock()
        .expect("lock")
        .iter()
        .filter_map(|e| match e {
            crate::domain::ports::ValueEvent::ChangeFailed { tenant_id, .. } => Some(*tenant_id),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn the_impact_report_skips_standalone_descendants_and_honours_its_limit() {
    let h = Harness::new().await;
    h.declare("flag", scope_class::CASCADING).await;
    let t = &h.base.tree;
    let conn = h.base.db.conn().expect("connection");
    let declaration = h
        .base
        .resolver
        .find_declaration(&conn, &h.base.key("flag"))
        .await
        .expect("lookup")
        .expect("declared");

    // Setting `true` at the root: `a`, `b` and `c` change; `s` is standalone
    // and never counted, even though it hangs below `a`.
    let report = h
        .coordinator
        .writer()
        .impact(
            &conn,
            &declaration,
            ScopeTarget::Platform,
            &json!(true),
            None,
        )
        .await
        .expect("report");
    let listed: Vec<Uuid> = report.changed.iter().map(|e| e.tenant_id).collect();
    assert!(
        !listed.contains(&t.s),
        "a standalone descendant is not listed"
    );
    assert_eq!(report.total_changed, listed.len());
    assert!(!report.truncated);

    // The limit bounds the list without changing the count.
    let bounded = h
        .coordinator
        .writer()
        .impact(
            &conn,
            &declaration,
            ScopeTarget::Platform,
            &json!(true),
            Some(1),
        )
        .await
        .expect("report");
    assert_eq!(bounded.changed.len(), 1);
    assert_eq!(bounded.total_changed, report.total_changed);

    // A limit outside the permitted band is clamped rather than refused, and
    // the walk never blocks a write: it stores nothing and emits no record.
    for limit in [0, usize::MAX] {
        let clamped = h
            .coordinator
            .writer()
            .impact(
                &conn,
                &declaration,
                ScopeTarget::Platform,
                &json!(true),
                Some(limit),
            )
            .await
            .expect("report");
        assert!(clamped.changed.len() <= report.total_changed.max(1));
    }
    assert!(h.published.events.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn a_non_cascading_setting_has_no_impact_to_report() {
    let h = Harness::new().await;
    h.declare("only_here", scope_class::LOCAL).await;
    let conn = h.base.db.conn().expect("connection");
    let declaration = h
        .base
        .resolver
        .find_declaration(&conn, &h.base.key("only_here"))
        .await
        .expect("lookup")
        .expect("declared");
    let report = h
        .coordinator
        .writer()
        .impact(
            &conn,
            &declaration,
            ScopeTarget::Platform,
            &json!(true),
            None,
        )
        .await
        .expect("report");
    assert!(report.changed.is_empty());
    assert_eq!(report.total_changed, 0);
    assert!(!report.truncated);
}

#[tokio::test]
async fn history_of_a_retired_declaration_is_still_readable() {
    let h = Harness::new().await;
    let d = h.declare("flag", scope_class::CASCADING).await;
    let root = h.base.tree.root;
    h.set(&actor(root), "flag", None, json!(true), Some("absent"))
        .await
        .expect("a change to remember");

    // Retiring the declaration does not touch what was recorded about it: the
    // trail outlives the setting, which is the point of keeping it.
    h.base.retire(d).await;
    assert_eq!(h.history("flag").await, vec!["create"]);
    assert_eq!(
        h.history("flag").await.len(),
        1,
        "the record survives the retirement"
    );
    let _ = AuditOperation::Create;
}

// --- Staging a secret ahead of the batch ---------------------------------

#[tokio::test]
async fn staging_a_secret_needs_no_step_up_and_answers_a_token_only() {
    // No verifier is bound, so every write that needs step-up is refused ...
    let h = Harness::new().await;
    let d = h.declare_secret("api_token").await;
    let root = h.base.tree.root;
    let admin = actor(root);
    let direct = h
        .set(&admin, "api_token", None, json!("hunter2"), Some("absent"))
        .await;
    assert!(
        matches!(direct, Err(DomainError::StepUpRequired { .. })),
        "{direct:?}"
    );

    // ... while staging goes through: the plaintext is in the store, a row
    // waits, nothing live changed, and the caller holds a token and an expiry.
    let before = OffsetDateTime::now_utc();
    let pending = h
        .stage(&admin, "api_token", None, json!("hunter2"))
        .await
        .expect("staged");
    assert_eq!(pending.declaration_id, d);
    assert_eq!(pending.tenant_id, root);
    assert_eq!(pending.subject_id, admin.subject());
    assert!(pending.expires_at > before + PENDING_SECRET_TTL - Duration::minutes(1));
    assert!(pending.expires_at <= OffsetDateTime::now_utc() + PENDING_SECRET_TTL);
    assert_eq!(h.secrets.held(), vec![pending.secret_ref.clone()]);
    assert_eq!(
        h.secrets
            .entries
            .lock()
            .expect("lock")
            .get(&pending.secret_ref)
            .map(String::as_str),
        Some("hunter2")
    );
    assert!(h.rows(d).await.is_empty(), "nothing live changed");
    let row = h.pending(pending.id).await.expect("the row waits");
    assert_eq!(row.secret_ref, pending.secret_ref);

    // Audited as a stage, distinct from a commit, with the image masked.
    let records = h.history_records("api_token").await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].operation, AuditOperation::Stage);
    assert_eq!(records[0].post_image, Some(AuditValue::Masked));
    assert_eq!(records[0].actor, admin.subject());
}

#[tokio::test]
async fn a_batch_change_naming_the_token_adopts_the_staged_entry_without_a_second_store_leg() {
    let h = Harness::with_step_up(Arc::new(FixedStepUp::verified())).await;
    let d = h.declare_secret("api_token").await;
    let root = h.base.tree.root;
    let admin = actor(root);
    let pending = h
        .stage(&admin, "api_token", None, json!("hunter2"))
        .await
        .expect("staged");
    let stores_after_stage = h.stores();

    let outcome = h
        .coordinator
        .batch(
            &admin,
            one_change(h.base.key("api_token"), None, pending_value(&pending)),
        )
        .await
        .expect("the batch runs");
    let committed = outcome.results[0].as_ref().expect("committed");
    assert_eq!(committed.new_value, Some(json!(pending.secret_ref)));
    assert_eq!(committed.operation, AuditOperation::Create);

    // One store leg, at the stage; the row points at that entry; the token is spent.
    assert_eq!(h.stores(), stores_after_stage, "no second store leg");
    let rows = h.rows(d).await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].value.is_none());
    assert_eq!(
        rows[0].secret_ref.as_deref(),
        Some(pending.secret_ref.as_str())
    );
    assert!(h.pending(pending.id).await.is_none(), "single-use");
    assert_eq!(h.secrets.held(), vec![pending.secret_ref.clone()]);
    assert!(h.deleted().is_empty(), "the live entry was never released");
    assert_eq!(h.history("api_token").await, vec!["create", "stage"]);

    // The spent token buys nothing a second time.
    let again = h
        .coordinator
        .batch(
            &admin,
            vec![BatchChange {
                key: h.base.key("api_token"),
                tenant: None,
                op: None,
                value: Some(pending_value(&pending)),
                if_match: Some(committed.etag.clone()),
            }],
        )
        .await
        .expect("the batch runs");
    let err = again.results[0].as_ref().expect_err("rejected");
    assert!(is_invalid_pending(err), "{err:?}");
}

#[tokio::test]
async fn a_token_whose_commit_fails_is_still_there_and_still_buys_the_write() {
    let h = Harness::with_step_up(Arc::new(FixedStepUp::verified())).await;
    let d = h.declare_secret("api_token").await;
    let root = h.base.tree.root;
    let admin = actor(root);
    let pending = h
        .stage(&admin, "api_token", None, json!("hunter2"))
        .await
        .expect("staged");

    // The batch adopts the token but its commit is refused on the tag. The
    // row is consumed inside that commit, so a commit that fails leaves it;
    // and the entry was never this write's to release.
    let refused = h
        .coordinator
        .batch(
            &admin,
            vec![BatchChange {
                key: h.base.key("api_token"),
                tenant: None,
                op: None,
                value: Some(pending_value(&pending)),
                if_match: Some("stale".to_owned()),
            }],
        )
        .await
        .expect("the batch runs");
    let err = refused.results[0].as_ref().expect_err("stale tag");
    assert!(
        matches!(err, DomainError::PreconditionFailed { .. }),
        "{err:?}"
    );
    assert!(h.pending(pending.id).await.is_some(), "the token survives");
    assert_eq!(h.secrets.held(), vec![pending.secret_ref.clone()]);
    assert!(h.deleted().is_empty(), "the staged entry was not released");
    assert!(h.rows(d).await.is_empty(), "nothing live changed");

    // The same token, with the right tag: the write lands and the token is spent.
    let outcome = h
        .coordinator
        .batch(
            &admin,
            one_change(h.base.key("api_token"), None, pending_value(&pending)),
        )
        .await
        .expect("the batch runs");
    let committed = outcome.results[0].as_ref().expect("committed");
    assert_eq!(committed.new_value, Some(json!(pending.secret_ref)));
    assert!(
        h.pending(pending.id).await.is_none(),
        "single-use, once it landed"
    );
    assert_eq!(h.secrets.held(), vec![pending.secret_ref.clone()]);
}

#[tokio::test]
async fn the_sweep_keeps_a_row_whose_entry_it_could_not_release_and_retries_it() {
    let h = Harness::new().await;
    let d = h.declare_secret("api_token").await;
    let root = h.base.tree.root;
    let subject = actor(root).subject();
    let stale = h
        .insert_pending(
            d,
            root,
            &subject,
            "stale-ref",
            OffsetDateTime::now_utc() - Duration::minutes(1),
        )
        .await;

    // The store is down: the release fails, and the row stays as the durable
    // handle on the entry for the next pass.
    h.secrets.go_down();
    assert_eq!(
        h.coordinator
            .sweep_expired(100, &running())
            .await
            .expect("sweep"),
        0
    );
    assert!(h.pending(stale.id).await.is_some(), "kept for the retry");
    assert_eq!(h.secrets.held(), vec!["stale-ref".to_owned()]);

    // The store is back: the next pass releases the entry, then drops the row.
    h.secrets
        .unavailable
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(
        h.coordinator
            .sweep_expired(100, &running())
            .await
            .expect("sweep"),
        1
    );
    assert!(h.pending(stale.id).await.is_none());
    assert_eq!(h.deleted(), vec!["stale-ref".to_owned()]);
    assert!(h.secrets.held().is_empty());
}

#[tokio::test]
async fn a_claim_re_asserts_the_expiry_in_the_statement_that_consumes_the_row() {
    let h = Harness::new().await;
    let d = h.declare_secret("api_token").await;
    let root = h.base.tree.root;
    let subject = actor(root).subject();
    let now = OffsetDateTime::now_utc();
    let row = h
        .insert_pending(d, root, &subject, "ref", now + Duration::seconds(30))
        .await;
    let conn = h.base.db.conn().expect("connection");
    let all = AccessScope::allow_all();

    // Past the expiry the statement matches nothing, and the row stays.
    assert!(
        !PendingSecretRepo
            .claim(&conn, &all, row.id, now + Duration::minutes(1))
            .await
            .expect("claim")
    );
    assert!(h.pending(row.id).await.is_some());

    // Ahead of it, the claim consumes the row — once.
    assert!(
        PendingSecretRepo
            .claim(&conn, &all, row.id, now)
            .await
            .expect("claim")
    );
    assert!(
        !PendingSecretRepo
            .claim(&conn, &all, row.id, now)
            .await
            .expect("claim")
    );
}

#[tokio::test]
async fn a_token_of_another_subject_setting_tenant_or_past_expiry_is_rejected_and_the_row_kept() {
    let h = Harness::with_step_up(Arc::new(FixedStepUp::verified())).await;
    let d = h.declare_secret("api_token").await;
    let other = h.declare_secret("other_token").await;
    let root = h.base.tree.root;
    let a = h.base.tree.a;
    let admin = actor(root);
    let pending = h
        .stage(&admin, "api_token", None, json!("hunter2"))
        .await
        .expect("staged");

    let attempts = vec![
        (
            "another subject",
            actor(root),
            h.base.key("api_token"),
            None,
        ),
        (
            "another setting",
            admin.clone(),
            h.base.key("other_token"),
            None,
        ),
        (
            "another tenant",
            admin.clone(),
            h.base.key("api_token"),
            Some(a),
        ),
    ];
    for (case, who, key, tenant) in attempts {
        let outcome = h
            .coordinator
            .batch(&who, one_change(key, tenant, pending_value(&pending)))
            .await
            .expect("the batch runs");
        let err = outcome.results[0].as_ref().expect_err(case);
        assert!(is_invalid_pending(err), "{case}: {err:?}");
        assert!(
            h.pending(pending.id).await.is_some(),
            "{case}: the row is untouched"
        );
    }
    assert!(h.rows(d).await.is_empty());
    assert!(h.rows(other).await.is_empty());
    assert_eq!(h.secrets.held(), vec![pending.secret_ref.clone()]);

    // Expired: the row is the sweep's, not the batch's.
    let stale = h
        .insert_pending(
            d,
            root,
            &admin.subject(),
            "stale-ref",
            OffsetDateTime::now_utc() - Duration::seconds(1),
        )
        .await;
    let outcome = h
        .coordinator
        .batch(
            &admin,
            one_change(h.base.key("api_token"), None, pending_value(&stale)),
        )
        .await
        .expect("the batch runs");
    let err = outcome.results[0].as_ref().expect_err("expired");
    assert!(is_invalid_pending(err), "{err:?}");
    assert!(h.pending(stale.id).await.is_some());
    assert!(h.rows(d).await.is_empty());
}

#[tokio::test]
async fn staging_a_non_secret_declaration_is_refused_and_nothing_is_stored() {
    let h = Harness::new().await;
    h.declare("flag", scope_class::CASCADING).await;
    let root = h.base.tree.root;
    let refused = h.stage(&actor(root), "flag", None, json!(true)).await;
    assert!(
        matches!(
            &refused,
            Err(DomainError::Validation { code, .. }) if *code == field::NOT_A_SECRET
        ),
        "{refused:?}"
    );
    assert_eq!(h.stores(), 0);
    assert!(h.all_pending().await.is_empty());
    assert!(h.history("flag").await.is_empty());
}

#[tokio::test]
async fn staging_with_the_store_down_is_refused_and_leaves_only_the_intent_for_the_sweep() {
    let h = Harness::new().await;
    h.declare_secret("api_token").await;
    let root = h.base.tree.root;
    h.secrets.go_down();
    let refused = h
        .stage(&actor(root), "api_token", None, json!("hunter2"))
        .await;
    assert!(
        matches!(refused, Err(DomainError::Unavailable { .. })),
        "{refused:?}"
    );
    // A store that cannot answer does not say whether the entry exists, so
    // the intent row written before the create stays for the sweep; no token
    // was handed out, nothing live changed, and nothing was recorded.
    let rows = h.all_pending().await;
    assert_eq!(rows.len(), 1, "the intent row is the sweep's now");
    assert!(h.secrets.held().is_empty(), "nothing landed in the store");
    assert!(h.history("api_token").await.is_empty());
}

#[tokio::test]
async fn the_sweep_clamps_its_limit_to_the_bound_whoever_calls_it() {
    let h = Harness::new().await;
    let d = h.declare_secret("api_token").await;
    let root = h.base.tree.root;
    let subject = actor(root).subject();
    let expired = OffsetDateTime::now_utc() - Duration::minutes(1);
    let over = usize::try_from(SWEEP_LIMIT).expect("fits") + 1;
    for i in 0..over {
        h.insert_pending(d, root, &subject, &format!("ref-{i}"), expired)
            .await;
    }

    // A caller asking for ten thousand gets the bound, and the rest waits
    // for the next pass.
    let released = h
        .coordinator
        .sweep_expired(10_000, &running())
        .await
        .expect("sweep");
    assert_eq!(released, usize::try_from(SWEEP_LIMIT).expect("fits"));
    assert_eq!(h.all_pending().await.len(), 1);
    assert_eq!(
        h.coordinator
            .sweep_expired(10_000, &running())
            .await
            .expect("sweep"),
        1
    );
}

#[tokio::test]
async fn the_sweep_releases_expired_stages_with_their_entries_and_keeps_live_ones() {
    let h = Harness::new().await;
    let d = h.declare_secret("api_token").await;
    let root = h.base.tree.root;
    let subject = actor(root).subject();
    let now = OffsetDateTime::now_utc();
    let stale = h
        .insert_pending(d, root, &subject, "stale-ref", now - Duration::minutes(1))
        .await;
    let live = h
        .insert_pending(d, root, &subject, "live-ref", now + Duration::minutes(9))
        .await;

    let released = h
        .coordinator
        .sweep_expired(100, &running())
        .await
        .expect("sweep");
    assert_eq!(released, 1);
    assert!(h.pending(stale.id).await.is_none());
    assert!(h.pending(live.id).await.is_some());
    assert_eq!(h.deleted(), vec!["stale-ref".to_owned()]);
    assert_eq!(h.secrets.held(), vec!["live-ref".to_owned()]);

    // Nothing left to sweep, and a second pass says so.
    assert_eq!(
        h.coordinator
            .sweep_expired(100, &running())
            .await
            .expect("sweep"),
        0
    );
}

/// Two step-up-gated `set`s at tenant `a`, whose effective access consults the
/// tenant chain — so a transient resolver outage can hit the up-front pass.
async fn two_gated_sets(h: &Harness) -> (Uuid, Uuid, Vec<BatchChange>) {
    let one = h
        .base
        .declare_typed("one", scope_class::CASCADING, json!(false), BOOL, "public")
        .await;
    let two = h
        .base
        .declare_typed("two", scope_class::CASCADING, json!(false), BOOL, "public")
        .await;
    let changes = ["one", "two"]
        .into_iter()
        .map(|name| BatchChange {
            key: h.base.key(name),
            tenant: None,
            op: None,
            value: Some(json!(true)),
            if_match: Some("absent".to_owned()),
        })
        .collect();
    (one, two, changes)
}

#[tokio::test]
async fn a_transient_failure_before_the_loop_cannot_skip_step_up() {
    // The up-front pass reads both declarations while the tenant resolver is
    // briefly down, so it sees no step-up requirement; by the loop the
    // resolver is back and each gate passes. The requirement must still hold.
    let verifier = CountingStepUp::refusing();
    let h = Harness::with_step_up(Arc::clone(&verifier) as Arc<dyn StepUpVerifier>).await;
    let (one, two, changes) = two_gated_sets(&h).await;
    h.base.hierarchy.fail_next_chains(2);

    let outcome = h
        .coordinator
        .batch(&actor(h.base.tree.a), changes)
        .await
        .expect("the batch runs; each entry reports its own refusal");

    assert!(verifier.calls() >= 1, "step-up was never asked");
    assert!(
        outcome
            .results
            .iter()
            .all(|r| matches!(r, Err(DomainError::StepUpRequired { .. }))),
        "{:?}",
        outcome.results
    );
    assert!(h.rows(one).await.is_empty());
    assert!(h.rows(two).await.is_empty());
}

#[tokio::test]
async fn after_a_transient_failure_step_up_is_still_asked_once_per_request() {
    let verifier = CountingStepUp::verified();
    let h = Harness::with_step_up(Arc::clone(&verifier) as Arc<dyn StepUpVerifier>).await;
    let (one, two, changes) = two_gated_sets(&h).await;
    h.base.hierarchy.fail_next_chains(2);

    let outcome = h
        .coordinator
        .batch(&actor(h.base.tree.a), changes)
        .await
        .expect("the batch runs");

    assert!(
        outcome.results.iter().all(Result::is_ok),
        "{:?}",
        outcome.results
    );
    assert_eq!(
        verifier.calls(),
        1,
        "one successful verification covers the request"
    );
    assert_eq!(h.rows(one).await.len(), 1);
    assert_eq!(h.rows(two).await.len(), 1);
}

#[tokio::test]
async fn an_authn_resolver_outage_is_unavailable_not_a_challenge_and_stores_nothing() {
    // Unavailable says retry; a challenge would send the person to
    // re-authenticate against a dependency that is down.
    let h = Harness::with_step_up(Arc::new(FixedStepUp::refusing(StepUpRefusal::Unavailable(
        "authn resolver down".to_owned(),
    ))))
    .await;
    let (one, two, changes) = two_gated_sets(&h).await;

    let outcome = h.coordinator.batch(&actor(h.base.tree.root), changes).await;

    assert!(
        matches!(outcome, Err(DomainError::Unavailable { .. })),
        "{outcome:?}"
    );
    assert!(h.rows(one).await.is_empty());
    assert!(h.rows(two).await.is_empty());
}

#[tokio::test]
async fn every_rejected_batch_entry_is_published_under_the_batchs_change_set() {
    // An operator reading the events back has to see the whole outcome of one
    // press: the entries that landed and the ones that did not, under one
    // change set — including an entry refused at the gate, before anything
    // about it was resolved.
    let h = Harness::new().await;
    h.declare("edited", scope_class::CASCADING).await;
    let root = h.base.tree.root;
    let nowhere = h.base.key("nowhere");
    let outcome = h
        .coordinator
        .batch(
            &actor(root),
            vec![
                entry(h.base.key("edited"), None, Some(json!(true)), "absent"),
                entry(nowhere.clone(), None, Some(json!(true)), "absent"),
            ],
        )
        .await
        .expect("the batch runs");
    assert!(outcome.results[0].is_ok(), "{:?}", outcome.results[0]);
    assert!(
        outcome.results[1].is_err(),
        "no declaration, refused at the gate"
    );

    let events = h.published.events.lock().expect("lock");
    let changed = events.iter().find_map(|e| match e {
        crate::domain::ports::ValueEvent::Changed { change_set_id, .. } => Some(*change_set_id),
        _ => None,
    });
    let failed = events.iter().find_map(|e| match e {
        crate::domain::ports::ValueEvent::ChangeFailed {
            key,
            tenant_id,
            change_set_id,
            ..
        } if key == nowhere.as_str() => Some((*tenant_id, *change_set_id)),
        _ => None,
    });
    assert_eq!(changed, Some(outcome.change_set_id), "{events:?}");
    assert_eq!(
        failed,
        Some((root, outcome.change_set_id)),
        "the gate refusal is published under the same change set, at the caller's own scope: \
         {events:?}"
    );
}

#[tokio::test]
async fn a_rejected_secret_never_carries_its_plaintext_into_the_answer_or_the_event() {
    // A secret that fails its type is still a secret: neither the answer nor
    // the rejection event — which the log prints and a broker would carry —
    // may quote what was submitted.
    let h = Harness::with_step_up(Arc::new(FixedStepUp::verified())).await;
    h.declare_secret("api_token").await;
    let admin = actor(h.base.tree.root);
    let err = h
        .set(
            &admin,
            "api_token",
            None,
            json!({ "token": "sk-live-TOPSECRET" }),
            Some("absent"),
        )
        .await
        .expect_err("not a string");
    assert!(matches!(err, DomainError::Validation { .. }), "{err:?}");
    assert!(!err.to_string().contains("TOPSECRET"), "{err}");
    let events = h.published.events.lock().expect("lock");
    let reason = events
        .iter()
        .find_map(|e| match e {
            crate::domain::ports::ValueEvent::ChangeFailed { reason, .. } => Some(reason.clone()),
            _ => None,
        })
        .expect("a rejection event");
    assert!(!reason.contains("TOPSECRET"), "{reason}");
    assert!(h.secrets.held().is_empty(), "nothing reached the store");
}

/// A lifecycle token nobody has cancelled.
fn running() -> tokio_util::sync::CancellationToken {
    tokio_util::sync::CancellationToken::new()
}

#[tokio::test]
async fn a_stopped_lifecycle_releases_nothing_more_and_keeps_every_row() {
    // The sweep looks at the lifecycle before each row: a shutdown waits for
    // at most the release already in flight, never for the rest of the batch.
    // What it did not reach keeps its row, the durable handle on its entry.
    let h = Harness::new().await;
    let d = h.declare_secret("api_token").await;
    let root = h.base.tree.root;
    let subject = actor(root).subject();
    let expired = OffsetDateTime::now_utc() - Duration::minutes(1);
    for i in 0..3 {
        h.insert_pending(d, root, &subject, &format!("ref-{i}"), expired)
            .await;
    }
    let stopped = tokio_util::sync::CancellationToken::new();
    stopped.cancel();

    assert_eq!(
        h.coordinator
            .sweep_expired(100, &stopped)
            .await
            .expect("sweep"),
        0
    );
    assert_eq!(h.all_pending().await.len(), 3, "every row kept");
    assert!(h.deleted().is_empty(), "no entry released");

    // A running lifecycle picks them up on its next pass.
    assert_eq!(
        h.coordinator
            .sweep_expired(100, &running())
            .await
            .expect("sweep"),
        3
    );
}

#[tokio::test]
async fn a_secret_write_with_a_stale_or_missing_tag_never_reaches_the_store() {
    // The tag is the cheapest check and the one a concurrent editor trips
    // most: it is judged before the plaintext goes anywhere, so a refused
    // write leaves no entry to release, no intent row to sweep, and no
    // compensating delete to fail.
    let h = Harness::with_step_up(Arc::new(FixedStepUp::verified())).await;
    h.declare_secret("api_token").await;
    let admin = actor(h.base.tree.root);
    let first = h
        .set(&admin, "api_token", None, json!("hunter2"), Some("absent"))
        .await
        .expect("first write");
    let stores_after_first = h.stores();
    let pending_after_first = h.all_pending().await.len();

    for (tag, expected) in [
        (Some("absent"), "stale"),
        (Some("not-a-tag"), "stale"),
        (None, "required"),
    ] {
        let err = h
            .set(&admin, "api_token", None, json!("hunter3"), tag)
            .await
            .expect_err(expected);
        match expected {
            "stale" => assert!(
                matches!(err, DomainError::PreconditionFailed { .. }),
                "{err:?}"
            ),
            _ => assert!(
                matches!(err, DomainError::PreconditionRequired { .. }),
                "{err:?}"
            ),
        }
    }
    assert_eq!(
        h.stores(),
        stores_after_first,
        "no plaintext went to the store"
    );
    assert_eq!(
        h.all_pending().await.len(),
        pending_after_first,
        "no intent row written"
    );
    assert!(h.deleted().is_empty(), "nothing to compensate");

    // The current tag still writes, as before.
    h.set(
        &admin,
        "api_token",
        None,
        json!("hunter3"),
        Some(&first.etag),
    )
    .await
    .expect("current tag");
    assert_eq!(h.stores(), stores_after_first + 1);
}

/// A Secret Manager whose store call, once the entry is in the store and
/// before it answers, retires and purges a declaration: the purge that wins
/// the race against a secret write in flight.
struct PurgesWhileStoring {
    inner: Arc<RecordingSecrets>,
    db: Arc<toolkit_db::DBProvider<toolkit_db::DbError>>,
    declaration: Arc<std::sync::OnceLock<Uuid>>,
}

#[async_trait::async_trait]
impl crate::domain::ports::SecretManager for PurgesWhileStoring {
    fn mint_reference(&self, key: &str, tenant: Uuid) -> String {
        self.inner.mint_reference(key, tenant)
    }

    async fn store_secret(
        &self,
        key: &str,
        tenant: Uuid,
        secret_ref: &str,
        plaintext: &serde_json::Value,
    ) -> Result<(), DomainError> {
        self.inner
            .store_secret(key, tenant, secret_ref, plaintext)
            .await?;
        let declaration = *self.declaration.get().expect("the declaration is declared");
        let conn = self.db.conn().expect("connection");
        let scope = AccessScope::allow_all();
        DeclarationRepo
            .set_status(&conn, &scope, declaration, DeclarationStatus::Retired, None)
            .await
            .expect("retired");
        let current = DeclarationRepo
            .find(
                &conn,
                &scope,
                &crate::domain::category::visibility::domain_visibility(&scope),
                declaration,
            )
            .await
            .expect("lookup")
            .expect("row");
        DeclarationRepo
            .delete(&conn, &scope, declaration, current.updated_at)
            .await
            .expect("purged");
        Ok(())
    }

    async fn resolve_plaintext(
        &self,
        key: &str,
        tenant: Uuid,
        secret_ref: &str,
    ) -> Result<SecretString, DomainError> {
        self.inner.resolve_plaintext(key, tenant, secret_ref).await
    }

    async fn delete_secret(
        &self,
        key: &str,
        tenant: Uuid,
        secret_ref: &str,
    ) -> Result<(), DomainError> {
        self.inner.delete_secret(key, tenant, secret_ref).await
    }
}

/// A harness whose store purges `name`'s declaration while it stores, and the
/// declaration's id.
async fn racing_harness(name: &str) -> (Harness, Uuid) {
    // The declaration is declared after the harness exists, so the store learns
    // its id through a cell it reads when it is first called.
    let cell = Arc::new(std::sync::OnceLock::<Uuid>::new());
    let for_store = Arc::clone(&cell);
    let h = Harness::with_store(Arc::new(FixedStepUp::verified()), move |base, inner| {
        Arc::new(PurgesWhileStoring {
            inner,
            db: Arc::clone(&base.db),
            declaration: for_store,
        })
    })
    .await;
    let id = h.declare_secret(name).await;
    cell.set(id).expect("set once");
    (h, id)
}

#[tokio::test]
async fn a_stage_that_a_purge_raced_releases_its_entry_and_answers_not_found() {
    let (h, id) = racing_harness("api_token").await;
    let admin = actor(h.base.tree.root);

    let err = h
        .stage(&admin, "api_token", None, json!("hunter2"))
        .await
        .expect_err("the declaration was purged while the entry was being stored");

    assert!(
        matches!(
            err,
            DomainError::NotFound {
                resource: "declaration"
            }
        ),
        "{err:?}"
    );
    assert!(
        h.secrets.held().is_empty(),
        "the entry stored before the purge is released: {:?}",
        h.secrets.held()
    );
    assert_eq!(h.deleted().len(), 1, "released exactly once");
    assert!(h.all_pending().await.is_empty());
    let conn = h.base.db.conn().expect("connection");
    assert!(
        DeclarationRepo
            .find(
                &conn,
                &AccessScope::allow_all(),
                &crate::domain::category::visibility::domain_visibility(&AccessScope::allow_all()),
                id,
            )
            .await
            .expect("lookup")
            .is_none(),
        "the purge stands"
    );
}

#[tokio::test]
async fn a_purge_racing_a_value_write_that_stores_a_secret_leaves_no_entry_unreleased() {
    let (h, id) = racing_harness("api_token").await;
    let admin = actor(h.base.tree.root);

    // The write is in flight — its entry is in the store — when the purge
    // lands; the commit then finds no declaration.
    let err = h
        .set(&admin, "api_token", None, json!("hunter2"), Some("absent"))
        .await
        .expect_err("the write is refused");

    assert!(
        matches!(err, DomainError::NotFound { .. }),
        "refused as the setting being gone: {err:?}"
    );
    assert_eq!(h.stores(), 1, "the entry did reach the store");
    assert!(
        h.secrets.held().is_empty(),
        "and every entry the write stored was released: {:?}",
        h.secrets.held()
    );
    assert_eq!(h.deleted().len(), 1);
    assert!(h.all_pending().await.is_empty(), "no intent row is left");
    assert!(h.rows(id).await.is_empty(), "no value row was committed");
}

// ---- Write metrics: `settings_changes_total` beside
// `settings_value_writes_total`, and the step-up outcome of a batch.

const SERVICE: &str = "gts.cf.core.security.subject_service.v1~";

#[tokio::test]
async fn a_set_a_revert_a_remove_and_a_clone_each_count_one_committed_change_of_their_type() {
    let h = Harness::new().await;
    h.declare("flag", scope_class::CASCADING).await;
    let t = &h.base.tree;
    let admin = actor(t.root);
    let key = h.base.key("flag");

    let first = h
        .set(&admin, "flag", Some(t.b), json!(true), Some("absent"))
        .await
        .expect("set");
    h.coordinator
        .change(
            &admin,
            &key,
            Some(t.b),
            Change::Revert,
            Some(&first.etag),
            StepUpOperation::Revert,
        )
        .await
        .expect("revert");
    let again = h
        .set(&admin, "flag", Some(t.b), json!(true), Some("absent"))
        .await
        .expect("set again");
    h.coordinator
        .change(
            &admin,
            &key,
            Some(t.b),
            Change::Remove,
            Some(&again.etag),
            StepUpOperation::Remove,
        )
        .await
        .expect("remove");
    h.set(&admin, "flag", Some(t.a), json!(true), Some("absent"))
        .await
        .expect("a source to clone");
    h.coordinator
        .clone_value(&admin, &key, Some(t.a), Some(t.c), Some("absent"))
        .await
        .expect("clone");

    assert_eq!(
        h.metrics.changes(),
        vec![
            ("set", "committed"),
            ("revert", "committed"),
            ("set", "committed"),
            ("remove", "committed"),
            ("set", "committed"),
            ("clone", "committed"),
        ]
    );
    assert_eq!(h.metrics.writes(), vec!["committed"; 6]);
}

#[tokio::test]
async fn a_gate_rejection_counts_one_rejected_change() {
    // The declaration requires step-up and no verifier is bound: the gate
    // refuses before anything is judged.
    let h = Harness::new().await;
    h.base
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;

    let err = h
        .set(
            &actor(h.base.tree.root),
            "strict",
            None,
            json!(true),
            Some("absent"),
        )
        .await
        .expect_err("refused at the gate");

    assert!(matches!(err, DomainError::StepUpRequired { .. }), "{err:?}");
    assert_eq!(h.metrics.changes(), vec![("set", "rejected")]);
    assert_eq!(h.metrics.writes(), vec!["rejected"]);
}

#[tokio::test]
async fn a_validation_rejection_counts_one_rejected_change() {
    let h = Harness::new().await;
    h.declare("flag", scope_class::CASCADING).await;

    let err = h
        .set(
            &actor(h.base.tree.root),
            "flag",
            None,
            json!("not a boolean"),
            Some("absent"),
        )
        .await
        .expect_err("refused on its value");

    assert!(matches!(err, DomainError::Validation { .. }), "{err:?}");
    assert_eq!(h.metrics.changes(), vec![("set", "rejected")]);
    assert_eq!(h.metrics.writes(), vec!["rejected"]);
}

#[tokio::test]
async fn a_commit_that_fails_counts_rejected_and_not_committed() {
    let h = Harness::new().await;
    let id = h.declare("flag", scope_class::CASCADING).await;
    let admin = actor(h.base.tree.root);
    let conn = h.base.db.conn().expect("connection");
    let gated = h
        .coordinator
        .writer()
        .gate(
            &conn,
            &admin,
            &h.base.key("flag"),
            None,
            crate::domain::writes::service::StepUpPolicy::Verify,
            StepUpOperation::Set,
        )
        .await
        .expect("active at the gate");
    // The declaration retires between the gate and the commit.
    h.base.retire(id).await;

    let err = h
        .coordinator
        .commit(
            &admin,
            gated,
            Change::Set(json!(true)),
            Some("absent"),
            Uuid::new_v4(),
        )
        .await
        .expect_err("refused at commit");

    assert!(matches!(err, DomainError::Retired { .. }), "{err:?}");
    assert_eq!(h.metrics.changes(), vec![("set", "rejected")]);
    assert_eq!(h.metrics.writes(), vec!["rejected"]);
}

#[tokio::test]
async fn a_batch_of_three_counts_three_changes() {
    let h = Harness::new().await;
    for name in ["one", "two", "three"] {
        h.declare(name, scope_class::CASCADING).await;
    }

    let outcome = h
        .coordinator
        .batch(
            &actor(h.base.tree.root),
            vec![
                entry(h.base.key("one"), None, Some(json!(true)), "absent"),
                entry(h.base.key("two"), Some("set"), Some(json!(true)), "absent"),
                entry(h.base.key("three"), None, Some(json!(true)), "absent"),
            ],
        )
        .await
        .expect("the batch runs");

    assert!(outcome.results.iter().all(Result::is_ok));
    assert_eq!(h.metrics.changes(), vec![("set", "committed"); 3]);
    assert_eq!(h.metrics.writes(), vec!["committed"; 3]);
}

#[tokio::test]
async fn a_batch_entry_refused_on_its_text_counts_a_write_rejection_and_no_change() {
    let h = Harness::new().await;
    h.declare("good", scope_class::CASCADING).await;
    h.declare("bad", scope_class::CASCADING).await;

    let outcome = h
        .coordinator
        .batch_entries(
            &actor(h.base.tree.root),
            vec![
                // A word that is not an operation, and a revert that brought a
                // value: the kind of change cannot be told.
                Ok(entry(
                    h.base.key("bad"),
                    Some("frobnicate"),
                    Some(json!(true)),
                    "absent",
                )),
                Ok(entry(
                    h.base.key("bad"),
                    Some("revert"),
                    Some(json!(true)),
                    "absent",
                )),
                // An entry the surface refused before it was a change.
                Err(RefusedEntry {
                    key: "not a key".to_owned(),
                    tenant: None,
                    error: DomainError::Validation {
                        field: "key".to_owned(),
                        code: field::VALIDATION,
                        message: "not a setting key".to_owned(),
                    },
                }),
                Ok(entry(h.base.key("good"), None, Some(json!(true)), "absent")),
            ],
        )
        .await
        .expect("the batch runs");

    assert!(outcome.results[..3].iter().all(Result::is_err));
    assert!(outcome.results[3].is_ok());
    assert_eq!(
        h.metrics.writes(),
        vec!["rejected", "rejected", "rejected", "committed"]
    );
    assert_eq!(
        h.metrics.changes(),
        vec![("set", "committed")],
        "an entry whose kind cannot be determined counts on the write signal only"
    );
}

#[tokio::test]
async fn a_batch_refused_as_a_whole_counts_nothing_per_entry() {
    let h = Harness::new().await;
    h.declare("flag", scope_class::CASCADING).await;
    let too_many: Vec<BatchChange> = (0..=BATCH_LIMIT)
        .map(|_| entry(h.base.key("flag"), None, Some(json!(true)), "absent"))
        .collect();

    h.coordinator
        .batch(&actor(h.base.tree.root), too_many)
        .await
        .expect_err("past the limit");

    assert!(h.metrics.writes().is_empty());
    assert!(h.metrics.changes().is_empty());
}

#[tokio::test]
async fn a_batch_by_a_service_principal_touching_a_step_up_declaration_counts_batch_service_principal()
 {
    let h = Harness::with_step_up(Arc::new(FixedStepUp::verified())).await;
    h.base
        .declare("gated", scope_class::CASCADING, json!(false))
        .await;
    let machine = actor_labelled(h.base.tree.root, Some(SERVICE));

    let err = h
        .coordinator
        .batch(
            &machine,
            vec![entry(
                h.base.key("gated"),
                None,
                Some(json!(true)),
                "absent",
            )],
        )
        .await
        .expect_err("refused up front");

    assert!(matches!(err, DomainError::Unauthorized { .. }), "{err:?}");
    assert_eq!(h.metrics.step_ups(), vec![("batch", "service_principal")]);
    assert!(h.metrics.changes().is_empty(), "no entry was judged");
    assert!(h.metrics.writes().is_empty());
}

#[tokio::test]
async fn a_staging_by_an_administrator_counts_no_step_up_and_one_by_a_service_principal_counts_stage()
 {
    let h = Harness::with_step_up(Arc::new(FixedStepUp::verified())).await;
    h.declare_secret("api_token").await;
    let root = h.base.tree.root;

    h.stage(&actor(root), "api_token", None, json!("hunter2"))
        .await
        .expect("staged");
    assert!(
        h.metrics.step_ups().is_empty(),
        "a staging asks no step-up: {:?}",
        h.metrics.step_ups()
    );

    h.stage(
        &actor_labelled(root, Some(SERVICE)),
        "api_token",
        None,
        json!("hunter2"),
    )
    .await
    .expect_err("a machine cannot stage");
    assert_eq!(h.metrics.step_ups(), vec![("stage", "service_principal")]);
}

#[tokio::test]
async fn a_staging_appends_one_record_and_counts_one_mutation_audit_event() {
    let h = Harness::with_step_up(Arc::new(FixedStepUp::verified())).await;
    h.declare_secret("api_token").await;

    h.stage(
        &actor(h.base.tree.root),
        "api_token",
        None,
        json!("hunter2"),
    )
    .await
    .expect("staged");

    assert_eq!(h.history_records("api_token").await.len(), 1);
    assert_eq!(h.security.audit_events(), vec!["mutation"]);
}

#[tokio::test]
async fn a_clone_refused_at_the_gate_counts_one_rejected_write_and_one_rejected_clone() {
    let h = Harness::new().await;
    h.base
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.base.tree;

    let err = h
        .coordinator
        .clone_value(
            &actor(t.root),
            &h.base.key("strict"),
            Some(t.a),
            Some(t.c),
            Some("absent"),
        )
        .await
        .expect_err("refused at the gate: step-up is required and no verifier is bound");

    assert!(matches!(err, DomainError::StepUpRequired { .. }), "{err:?}");
    assert_eq!(h.metrics.writes(), vec!["rejected"]);
    assert_eq!(h.metrics.changes(), vec![("clone", "rejected")]);
}

// --- the end-of-request cache broadcast ---------------------------------------

fn data_of(event: &event_broker_sdk::EventV1) -> serde_json::Value {
    event.data().cloned().expect("a body")
}

fn keys_in(event: &event_broker_sdk::EventV1) -> Vec<String> {
    data_of(event)["changed_keys"]
        .as_array()
        .expect("keys")
        .iter()
        .map(|k| k.as_str().expect("a key").to_owned())
        .collect()
}

#[tokio::test]
async fn a_batch_of_three_changes_at_two_tenants_publishes_two_broadcasts_after_the_evictions() {
    let probe_cache: Arc<std::sync::OnceLock<Arc<crate::domain::resolution::EffectiveCache>>> =
        Arc::default();
    let seeded_for = Arc::new(std::sync::OnceLock::<(String, Uuid)>::new());
    let mut gateway = RecordingGateway::ready(Uuid::new_v4());
    {
        let (cache, seeded) = (Arc::clone(&probe_cache), Arc::clone(&seeded_for));
        gateway.probe = Some(Arc::new(move || {
            let (key, tenant) = seeded.get().expect("seeded");
            cache.get().expect("cache").get(key, *tenant).is_none()
        }));
    }
    let gateway = Arc::new(gateway);
    let (h, metrics) = Harness::with_gateway(&gateway).await;
    let root = gateway.root.expect("root");
    h.declare("one", scope_class::CASCADING).await;
    h.declare("two", scope_class::CASCADING).await;
    h.declare("three", scope_class::CASCADING).await;
    let t = &h.base.tree;
    probe_cache.set(Arc::clone(&h.base.cache)).ok();
    // A cached value of the first key at the first tenant: gone when the
    // broadcast is handed to the broker.
    let first = h.base.key("one");
    h.base
        .cache
        .seed(Arc::new(crate::domain::resolution::cache::tests_entry(
            first.as_str(),
            t.a,
        )));
    seeded_for.set((first.as_str().to_owned(), t.a)).ok();

    let mut changes = vec![
        entry(h.base.key("one"), None, Some(json!(true)), "absent"),
        entry(h.base.key("two"), None, Some(json!(true)), "absent"),
        entry(h.base.key("three"), None, Some(json!(true)), "absent"),
    ];
    changes[0].tenant = Some(t.a);
    changes[1].tenant = Some(t.b);
    changes[2].tenant = Some(t.a);
    let outcome = h
        .coordinator
        .batch(&actor(t.root), changes)
        .await
        .expect("the batch runs");
    assert!(outcome.results.iter().all(Result::is_ok));

    let events = gateway.events();
    assert_eq!(events.len(), 2, "one broadcast per tenant touched");
    for event in &events {
        assert_eq!(event.subject_tenant(), root, "under the root tenant");
        assert_eq!(
            data_of(event)["change_set_id"],
            json!(outcome.change_set_id.to_string()),
            "under the request's change set"
        );
    }
    assert_eq!(events[0].subject(), t.a.to_string());
    assert_eq!(
        keys_in(&events[0]),
        [
            h.base.key("one").to_string(),
            h.base.key("three").to_string()
        ]
    );
    assert_eq!(events[1].subject(), t.b.to_string());
    assert_eq!(keys_in(&events[1]), [h.base.key("two").to_string()]);
    assert_eq!(metrics.all(), ["sent", "sent"]);
    assert_eq!(
        *gateway.probed.lock().unwrap(),
        [true, true],
        "the local cache was evicted before each publish"
    );
}

#[tokio::test]
async fn a_single_set_revert_remove_and_clone_each_publish_one_broadcast() {
    let gateway = Arc::new(RecordingGateway::ready(Uuid::new_v4()));
    let (h, metrics) = Harness::with_gateway(&gateway).await;
    h.declare("flag", scope_class::CASCADING).await;
    let t = &h.base.tree;
    let key = h.base.key("flag");
    let actor = actor(t.root);

    let set = h
        .set(&actor, "flag", Some(t.a), json!(true), Some("absent"))
        .await
        .expect("set");
    let reverted = h
        .coordinator
        .change(
            &actor,
            &key,
            Some(t.a),
            Change::Revert,
            Some(&set.etag),
            StepUpOperation::Revert,
        )
        .await
        .expect("revert");
    let set_again = h
        .set(&actor, "flag", Some(t.a), json!(true), Some("absent"))
        .await
        .expect("set again");
    let removed = h
        .coordinator
        .change(
            &actor,
            &key,
            Some(t.a),
            Change::Remove,
            Some(&set_again.etag),
            StepUpOperation::Remove,
        )
        .await
        .expect("remove");
    h.set(&actor, "flag", Some(t.a), json!(true), Some("absent"))
        .await
        .expect("a source row");
    let cloned = h
        .coordinator
        .clone_value(&actor, &key, Some(t.a), Some(t.c), Some("absent"))
        .await
        .expect("clone");

    let events = gateway.events();
    assert_eq!(events.len(), 6, "one per single-change request");
    let subjects: Vec<_> = events.iter().map(|e| e.subject().to_owned()).collect();
    assert_eq!(subjects[1], reverted.tenant_id.to_string());
    assert_eq!(subjects[3], removed.tenant_id.to_string());
    assert_eq!(
        subjects[5],
        cloned.tenant_id.to_string(),
        "a clone publishes for its target"
    );
    assert_eq!(cloned.tenant_id, t.c);
    assert_eq!(metrics.all(), ["sent"; 6]);
}

#[tokio::test]
async fn a_request_that_committed_nothing_publishes_nothing() {
    let gateway = Arc::new(RecordingGateway::ready(Uuid::new_v4()));
    let (h, metrics) = Harness::with_gateway(&gateway).await;
    h.declare("flag", scope_class::CASCADING).await;
    let t = &h.base.tree;
    // A stale tag: the change is refused.
    let refused = h
        .set(
            &actor(t.root),
            "flag",
            Some(t.a),
            json!(true),
            Some("stale"),
        )
        .await;
    assert!(refused.is_err());
    let batch = h
        .coordinator
        .batch(
            &actor(t.root),
            vec![entry(h.base.key("flag"), None, Some(json!(true)), "stale")],
        )
        .await
        .expect("the batch runs");
    assert!(batch.results[0].is_err());
    assert!(gateway.events().is_empty());
    assert!(metrics.all().is_empty(), "nothing counted either");
}

#[tokio::test]
async fn a_global_write_publishes_under_the_root_tenant_as_data_tenant() {
    let gateway = Arc::new(RecordingGateway::ready(Uuid::new_v4()));
    let (h, _) = Harness::with_gateway(&gateway).await;
    let root = gateway.root.expect("root");
    h.declare("wide", scope_class::GLOBAL).await;
    let t = &h.base.tree;
    h.set(&actor(t.root), "wide", None, json!(true), Some("absent"))
        .await
        .expect("global set");
    let events = gateway.events();
    assert_eq!(events.len(), 1);
    assert_eq!(data_of(&events[0])["tenant"], json!(root.to_string()));
    assert_eq!(events[0].subject(), root.to_string());
}

#[tokio::test]
async fn without_a_broker_the_write_commits_and_one_skipped_is_counted_per_tenant_touched() {
    let gateway = Arc::new(RecordingGateway::without_broker());
    let (h, metrics) = Harness::with_gateway(&gateway).await;
    let declared = h.declare("one", scope_class::CASCADING).await;
    h.declare("two", scope_class::CASCADING).await;
    let t = &h.base.tree;
    let mut first = entry(h.base.key("one"), None, Some(json!(true)), "absent");
    first.tenant = Some(t.a);
    let mut second = entry(h.base.key("two"), None, Some(json!(true)), "absent");
    second.tenant = Some(t.b);
    let mut third = entry(h.base.key("two"), None, Some(json!(false)), "absent");
    third.tenant = Some(t.a);
    let outcome = h
        .coordinator
        .batch(&actor(t.root), vec![first, second, third])
        .await
        .expect("the batch runs");
    assert!(
        outcome.results.iter().all(Result::is_ok),
        "no error to the caller"
    );
    assert_eq!(h.rows(declared).await.len(), 1, "the value committed");
    assert_eq!(metrics.all(), ["skipped", "skipped"]);
    assert!(gateway.events().is_empty());
}

#[tokio::test]
async fn an_unknown_root_tenant_skips_the_broadcast_and_builds_nothing() {
    let mut gateway = RecordingGateway::ready(Uuid::new_v4());
    gateway.root = None;
    gateway.state.root_tenant_known = false;
    let gateway = Arc::new(gateway);
    let (h, metrics) = Harness::with_gateway(&gateway).await;
    h.declare("flag", scope_class::CASCADING).await;
    let t = &h.base.tree;
    h.set(
        &actor(t.root),
        "flag",
        Some(t.a),
        json!(true),
        Some("absent"),
    )
    .await
    .expect("the write stands");
    assert_eq!(metrics.all(), ["skipped"]);
    assert!(gateway.events().is_empty());
}

#[tokio::test]
async fn a_refused_publish_never_fails_the_request_and_the_rest_are_skipped() {
    let mut gateway = RecordingGateway::ready(Uuid::new_v4());
    gateway.refuse = true;
    let gateway = Arc::new(gateway);
    let (h, metrics) = Harness::with_gateway(&gateway).await;
    h.declare("one", scope_class::CASCADING).await;
    let t = &h.base.tree;
    let mut a = entry(h.base.key("one"), None, Some(json!(true)), "absent");
    a.tenant = Some(t.a);
    let mut b = entry(h.base.key("one"), None, Some(json!(true)), "absent");
    b.tenant = Some(t.b);
    let outcome = h
        .coordinator
        .batch(&actor(t.root), vec![a, b])
        .await
        .expect("the batch runs");
    assert!(outcome.results.iter().all(Result::is_ok));
    assert_eq!(metrics.all(), ["failed", "skipped"]);
    assert_eq!(gateway.events().len(), 1, "the second was never attempted");
}
