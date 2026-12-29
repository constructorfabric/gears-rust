//! The write path over the resolution harness: gates, commit, fallthrough.

use std::sync::Arc;
use std::time::Duration;

use secrecy::SecretString;
use serde_json::{Value, json};
use settings_service_sdk::EffectiveSource;
use toolkit_db::legacy::DbExt;
use toolkit_db::test_support::QueryRecorder;
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use std::sync::atomic::Ordering;

use super::{
    Change, Committed, Gated, StagePrecondition, Staged, StepUpPolicy, ValueWriter, WriteActor,
};
use super::{ImpactPage, ImpactReport};
use crate::audit::{AuditOperation, AuditValue};
use crate::domain::access::{AccessRepository, RestrictionDraft, TenantAccess};
use crate::domain::declaration::DeclarationStatus;
use crate::domain::error::DomainError;
use crate::domain::ports::{
    NoMetrics, NoSecretManager, SecretManager, StepUpOperation, ValueEvent,
};
use crate::domain::resolution::{ScopeTarget, TenantHierarchy, scope_class};
use crate::domain::stepup::{StepUpRefusal, StepUpVerifier, USER_SUBJECT_TYPE};
use crate::domain::validation::TypeReader;
use crate::domain::value::ValueRepository;
use crate::infra::storage::access_repo::AccessRepo;
use crate::infra::storage::declaration_repo::DeclarationRepo;
use crate::infra::storage::pending_secret_repo::PendingSecretRepo;
use crate::infra::storage::value_repo::ValueRepo;
use crate::infra::type_validator::GtsTypeValidator;
use crate::test_support::{
    FakeHierarchy, FixedStepUp, RecordingAudit, RecordingPublisher, RecordingSecrets,
    ResolutionHarness, SECRET, resolution_catalogue,
};

type Writer =
    ValueWriter<DeclarationRepo, ValueRepo, AccessRepo, Arc<RecordingAudit>, PendingSecretRepo>;

struct WriteHarness {
    base: ResolutionHarness,
    writer: Arc<Writer>,
    audit: Arc<RecordingAudit>,
    published: Arc<RecordingPublisher>,
}

impl WriteHarness {
    async fn new() -> Self {
        Self::with_step_up(Arc::new(FixedStepUp::refusing(
            StepUpRefusal::NotConfigured,
        )))
        .await
    }

    async fn with_step_up(step_up: Arc<dyn StepUpVerifier>) -> Self {
        Self::build(step_up, Arc::new(NoSecretManager)).await
    }

    /// A harness whose Secret Manager keeps plaintext in memory and remembers
    /// what it released.
    async fn with_secrets() -> (Self, Arc<RecordingSecrets>) {
        let secrets = Arc::new(RecordingSecrets::default());
        let harness = Self::build(
            Arc::new(FixedStepUp::refusing(StepUpRefusal::NotConfigured)),
            Arc::clone(&secrets) as Arc<dyn SecretManager>,
        )
        .await;
        (harness, secrets)
    }

    /// A harness whose database records every statement.
    ///
    /// Its impact walk is given minutes instead of the real time budget. The
    /// tests that use it count round trips over subtrees of a thousand
    /// tenants; on a loaded machine such a walk can take longer than a
    /// second, and a walk cut by time reports nothing scanned.
    async fn recorded() -> (Self, QueryRecorder) {
        let (base, recorder) = ResolutionHarness::recorded().await;
        let harness = Self::over(
            base,
            Arc::new(FixedStepUp::refusing(StepUpRefusal::NotConfigured)),
            Arc::new(NoSecretManager),
            Some(Duration::from_secs(300)),
        );
        (harness, recorder)
    }

    /// A harness whose impact walk gives up after `budget`.
    async fn hurried(budget: Duration) -> Self {
        Self::over(
            ResolutionHarness::new().await,
            Arc::new(FixedStepUp::refusing(StepUpRefusal::NotConfigured)),
            Arc::new(NoSecretManager),
            Some(budget),
        )
    }

    async fn build(step_up: Arc<dyn StepUpVerifier>, secrets: Arc<dyn SecretManager>) -> Self {
        Self::over(ResolutionHarness::new().await, step_up, secrets, None)
    }

    fn over(
        base: ResolutionHarness,
        step_up: Arc<dyn StepUpVerifier>,
        secrets: Arc<dyn SecretManager>,
        impact_budget: Option<Duration>,
    ) -> Self {
        Self::validating(
            base,
            Arc::new(GtsTypeValidator::new(resolution_catalogue())),
            step_up,
            secrets,
            impact_budget,
        )
    }

    fn validating(
        base: ResolutionHarness,
        validator: Arc<dyn crate::domain::validation::TypeValidator>,
        step_up: Arc<dyn StepUpVerifier>,
        secrets: Arc<dyn SecretManager>,
        impact_budget: Option<Duration>,
    ) -> Self {
        let audit = Arc::new(RecordingAudit::default());
        let published = Arc::new(RecordingPublisher::default());
        let mut writer = ValueWriter::new(
            ValueRepo,
            Arc::clone(&base.resolver),
            validator,
            Arc::clone(&audit),
            step_up,
            secrets,
            PendingSecretRepo,
            Arc::clone(&published) as Arc<dyn crate::domain::ports::ChangePublisher>,
            Arc::new(NoMetrics),
        );
        if let Some(budget) = impact_budget {
            writer = writer.with_impact_budget(budget);
        }
        let writer = Arc::new(writer);
        Self {
            base,
            writer,
            audit,
            published,
        }
    }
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

fn service_actor(tenant: Uuid) -> WriteActor {
    WriteActor {
        ctx: SecurityContext::builder()
            .subject_id(Uuid::new_v4())
            .subject_tenant_id(tenant)
            .subject_type("gts.cf.core.security.subject_service.v1~")
            .build()
            .expect("context"),
        request_id: "req".to_owned(),
        step_up_token: None,
        visibility: crate::domain::category::DomainVisibility::Unrestricted,
    }
}

impl WriteHarness {
    /// Declare without step-up unless asked: most tests are about the rest.
    async fn declare(&self, name: &str, class: &str, default: Value) -> Uuid {
        let id = self.base.declare(name, class, default).await;
        self.clear_step_up(id).await;
        id
    }

    async fn clear_step_up(&self, id: Uuid) {
        self.clear_step_up_as(id, "public").await;
    }

    async fn clear_step_up_as(&self, id: Uuid, classification: &str) {
        self.set_metadata(id, classification, false).await;
    }

    /// Rewrite the declaration's metadata as an administrator's PATCH would,
    /// with no tag: what a concurrent edit leaves behind.
    async fn set_metadata(&self, id: Uuid, classification: &str, requires_step_up: bool) {
        use crate::domain::declaration::{DeclarationMetadata, DeclarationRepository};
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
                    requires_step_up,
                    anonymous_exposable: false,
                },
                None,
                true,
            )
            .await
            .expect("metadata");
    }

    async fn gate(
        &self,
        actor: &WriteActor,
        name: &str,
        target: Option<Uuid>,
    ) -> Result<Gated, DomainError> {
        let conn = self.base.db.conn().expect("connection");
        self.writer
            .gate(
                &conn,
                actor,
                &self.base.key(name),
                target,
                StepUpPolicy::Verify,
                StepUpOperation::Set,
            )
            .await
    }

    /// Gate, then commit in one transaction, then the after-commit step.
    async fn write(
        &self,
        actor: &WriteActor,
        name: &str,
        target: Option<Uuid>,
        change: Change,
        if_match: Option<&str>,
    ) -> Result<Committed, DomainError> {
        let gated = self.gate(actor, name, target).await?;
        self.commit_gated(actor, gated, change, if_match).await
    }

    /// The coordinator's sequence after the gate: stage outside, commit
    /// inside one transaction, discard on a refusal so a staged secret never
    /// outlives its write, the after-commit step on success.
    async fn commit_gated(
        &self,
        actor: &WriteActor,
        gated: Gated,
        change: Change,
        if_match: Option<&str>,
    ) -> Result<Committed, DomainError> {
        let staged = {
            let conn = self.base.db.conn().expect("connection");
            self.writer
                .stage(
                    &conn,
                    &gated,
                    actor,
                    change,
                    StagePrecondition::Judge(if_match),
                )
                .await?
        };
        self.commit_gated_staged(actor, gated, staged, if_match)
            .await
    }

    /// The commit alone, for a stage the test made earlier.
    async fn commit_gated_staged(
        &self,
        actor: &WriteActor,
        gated: Gated,
        staged: Staged,
        if_match: Option<&str>,
    ) -> Result<Committed, DomainError> {
        let writer = Arc::clone(&self.writer);
        let actor_owned = actor.clone();
        let if_match = if_match.map(str::to_owned);
        let gated_owned = gated.clone();
        let staged_owned = staged.clone();
        let outcome = self
            .base
            .db
            .db()
            .transaction_ref_mapped::<_, Committed, DomainError>(move |tx| {
                Box::pin(async move {
                    writer
                        .commit_in(
                            tx,
                            &gated_owned,
                            &staged_owned,
                            if_match.as_deref(),
                            &actor_owned,
                            Uuid::new_v4(),
                        )
                        .await
                })
            })
            .await;
        let committed = match outcome {
            Ok(committed) => committed,
            Err(err) => {
                let conn = self.base.db.conn().expect("connection");
                self.writer.discard(&conn, &gated, &staged).await;
                return Err(err);
            }
        };
        self.writer.evict(&committed);
        self.writer
            .publish_and_release(&committed, actor, None)
            .await;
        Ok(committed)
    }

    async fn restrict(&self, declaration: Uuid, tenant: Uuid, access: TenantAccess) {
        let conn = self.base.db.conn().expect("connection");
        AccessRepo
            .upsert(
                &conn,
                &AccessScope::allow_all(),
                RestrictionDraft {
                    declaration_id: declaration,
                    tenant_id: tenant,
                    access,
                    set_by: "root-admin".to_owned(),
                    set_by_tenant: None,
                },
                None,
            )
            .await
            .expect("row");
    }
}

#[tokio::test]
async fn a_set_creates_the_row_with_its_record_and_the_read_sees_it() {
    let h = WriteHarness::new().await;
    h.declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let root = h.base.tree.root;
    let admin = actor(root);

    let committed = h
        .write(
            &admin,
            "strict",
            Some(h.base.tree.a),
            Change::Set(json!(true)),
            Some("absent"),
        )
        .await
        .expect("commits");
    assert_eq!(committed.operation, AuditOperation::Create);
    assert_eq!(
        (committed.old_value.clone(), committed.new_value.clone()),
        (None, Some(json!(true)))
    );
    assert_ne!(committed.etag, "absent");
    assert_eq!(h.audit.operations(), vec!["create"]);
    assert!(matches!(
        h.published.events.lock().expect("lock").as_slice(),
        [ValueEvent::Changed { .. }]
    ));

    let read = h
        .base
        .resolve("strict", ScopeTarget::Tenant(h.base.tree.b))
        .await
        .expect("resolves");
    assert_eq!(read.value, json!(true));
    assert_eq!(read.source, EffectiveSource::Inherited);

    // A re-set presents the tag the write returned and is recorded as a change.
    let again = h
        .write(
            &admin,
            "strict",
            Some(h.base.tree.a),
            Change::Set(json!(false)),
            Some(&committed.etag),
        )
        .await
        .expect("commits");
    assert_eq!(again.operation, AuditOperation::Change);
    assert_eq!(again.old_value, Some(json!(true)));
    assert_eq!(h.audit.operations(), vec!["create", "change"]);
}

#[tokio::test]
async fn the_row_takes_the_classification_of_the_declaration_as_it_is_at_commit() {
    let h = WriteHarness::new().await;
    let id = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let admin = actor(h.base.tree.root);
    let tenant = h.base.tree.a;
    let gated = h
        .gate(&admin, "strict", Some(tenant))
        .await
        .expect("gated while public");

    // An administrator tightens the classification between the gate and the
    // commit. The resync that rides with that change can only touch rows that
    // exist at the time; this write's row does not yet.
    h.clear_step_up_as(id, "pii").await;

    let committed = h
        .commit_gated(&admin, gated, Change::Set(json!(true)), Some("absent"))
        .await
        .expect("commits");
    assert_eq!(committed.data_classification, "pii");
    let conn = h.base.db.conn().expect("connection");
    let row = ValueRepo
        .find_one(&conn, &AccessScope::allow_all(), id, tenant)
        .await
        .expect("lookup")
        .expect("row");
    assert_eq!(
        row.data_classification, "pii",
        "stamped from the row as it is inside the transaction, not the gate's snapshot"
    );
}

#[tokio::test]
async fn a_write_gated_before_a_restriction_is_refused_at_commit_and_lands_nowhere() {
    let h = WriteHarness::new().await;
    let a = h.base.tree.a;
    let delegate = actor(a);

    // `read_only`: the writer is refused, as it would have been at the gate.
    let strict = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let gated = h
        .gate(&delegate, "strict", None)
        .await
        .expect("overridable at the gate");
    h.restrict(strict, a, TenantAccess::ReadOnly).await;
    let err = h
        .commit_gated(&delegate, gated, Change::Set(json!(true)), Some("absent"))
        .await
        .expect_err("refused at commit");
    assert!(matches!(err, DomainError::Unauthorized { .. }), "{err:?}");
    {
        let conn = h.base.db.conn().expect("connection");
        assert!(
            ValueRepo
                .find_one(&conn, &AccessScope::allow_all(), strict, a)
                .await
                .expect("lookup")
                .is_none(),
            "nothing lands past a restriction"
        );
    }

    // `hidden`: absent, as at the gate — a writer learns nothing it may not see.
    let quiet = h
        .declare("quiet", scope_class::CASCADING, json!(false))
        .await;
    let gated = h
        .gate(&delegate, "quiet", None)
        .await
        .expect("overridable at the gate");
    h.restrict(quiet, a, TenantAccess::Hidden).await;
    let err = h
        .commit_gated(&delegate, gated, Change::Set(json!(true)), Some("absent"))
        .await
        .expect_err("refused at commit");
    assert!(matches!(err, DomainError::NotFound { .. }), "{err:?}");
    let conn = h.base.db.conn().expect("connection");
    assert!(
        ValueRepo
            .find_one(&conn, &AccessScope::allow_all(), quiet, a)
            .await
            .expect("lookup")
            .is_none()
    );
    assert!(h.audit.operations().is_empty(), "nothing to record");
}

#[tokio::test]
async fn a_write_gated_before_step_up_became_required_is_refused_at_commit() {
    // No verifier is configured: a write that needs step-up cannot get one.
    let h = WriteHarness::new().await;
    let id = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let admin = actor(h.base.tree.root);
    let tenant = h.base.tree.a;
    let gated = h
        .gate(&admin, "strict", Some(tenant))
        .await
        .expect("no step-up asked");

    // An administrator switches the requirement on between the gate and the
    // commit; no verified step-up stands behind this write.
    h.set_metadata(id, "public", true).await;
    let err = h
        .commit_gated(&admin, gated, Change::Set(json!(true)), Some("absent"))
        .await
        .expect_err("refused at commit");
    assert!(
        matches!(
            err,
            DomainError::StepUpRequired {
                reason: "missing",
                ..
            }
        ),
        "{err:?}"
    );
    let conn = h.base.db.conn().expect("connection");
    assert!(
        ValueRepo
            .find_one(&conn, &AccessScope::allow_all(), id, tenant)
            .await
            .expect("lookup")
            .is_none()
    );
}

#[tokio::test]
async fn a_write_gated_before_a_retire_is_refused_at_commit_and_lands_nowhere() {
    let h = WriteHarness::new().await;
    let id = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let admin = actor(h.base.tree.root);
    let gated = h
        .gate(&admin, "strict", Some(h.base.tree.a))
        .await
        .expect("active at the gate");

    // The declaration retires between the gate and the commit — an admin
    // retire or a module's major upgrade; either way the row is not live.
    {
        use crate::domain::declaration::DeclarationRepository;
        let conn = h.base.db.conn().expect("connection");
        DeclarationRepo
            .set_status(
                &conn,
                &AccessScope::allow_all(),
                id,
                DeclarationStatus::Retired,
                None,
            )
            .await
            .expect("retired");
    }

    let err = h
        .commit_gated(&admin, gated, Change::Set(json!(true)), Some("absent"))
        .await
        .expect_err("refused at commit");
    assert!(matches!(err, DomainError::Retired { .. }), "{err:?}");
    let conn = h.base.db.conn().expect("connection");
    assert!(
        ValueRepo
            .find_one(&conn, &AccessScope::allow_all(), id, h.base.tree.a)
            .await
            .expect("lookup")
            .is_none(),
        "nothing lands on a retired declaration"
    );
    assert!(h.audit.operations().is_empty(), "nothing to record");
}

#[tokio::test]
async fn the_row_write_itself_is_conditional_on_the_version_the_tag_was_compared_against() {
    use crate::domain::value::ValueDraft;
    let h = WriteHarness::new().await;
    let id = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let tenant = h.base.tree.a;
    h.base.set(id, tenant, json!(true)).await;
    let conn = h.base.db.conn().expect("connection");
    let all = AccessScope::allow_all();
    let row = ValueRepo
        .find_one(&conn, &all, id, tenant)
        .await
        .expect("lookup")
        .expect("row");
    let stale = row.last_change_at - time::Duration::seconds(1);

    // The comparison ran against a read; a row that moved since finds no
    // match at the write and the writer gets the same `412` a stale tag gets.
    let refused = ValueRepo
        .update(
            &conn,
            &all,
            row.id,
            Some(json!(false)),
            None,
            "b",
            None,
            stale,
        )
        .await
        .expect_err("moved");
    assert!(
        matches!(refused, DomainError::PreconditionFailed { .. }),
        "{refused:?}"
    );
    let refused = ValueRepo
        .delete(&conn, &all, id, tenant, stale)
        .await
        .expect_err("moved");
    assert!(
        matches!(refused, DomainError::PreconditionFailed { .. }),
        "{refused:?}"
    );
    let kept = ValueRepo
        .find_one(&conn, &all, id, tenant)
        .await
        .expect("lookup")
        .expect("row");
    assert_eq!(kept.value, Some(json!(true)), "untouched");

    // A first row is guarded by the unique index; the second first-writer
    // compared the absent-state tag, so its collision is a stale precondition.
    let duplicate = ValueRepo
        .insert(
            &conn,
            &all,
            ValueDraft {
                declaration_id: id,
                tenant_id: tenant,
                value: Some(json!(false)),
                secret_ref: None,
                data_classification: "public".to_owned(),
                needs_review: false,
                needs_review_detail: None,
                set_by: "b".to_owned(),
                set_by_tenant: None,
            },
        )
        .await
        .expect_err("second first writer");
    assert!(
        matches!(duplicate, DomainError::PreconditionFailed { .. }),
        "{duplicate:?}"
    );

    // At the version it read, the write lands.
    ValueRepo
        .update(
            &conn,
            &all,
            row.id,
            Some(json!(false)),
            None,
            "b",
            None,
            row.last_change_at,
        )
        .await
        .expect("current version");
}

#[tokio::test]
async fn a_stale_or_missing_tag_stores_nothing() {
    let h = WriteHarness::new().await;
    h.declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let admin = actor(h.base.tree.root);
    let first = h
        .write(
            &admin,
            "strict",
            None,
            Change::Set(json!(true)),
            Some("absent"),
        )
        .await
        .expect("commits");

    let stale = h
        .write(
            &admin,
            "strict",
            None,
            Change::Set(json!(false)),
            Some("absent"),
        )
        .await;
    assert!(
        matches!(stale, Err(DomainError::PreconditionFailed { .. })),
        "{stale:?}"
    );
    let missing = h
        .write(&admin, "strict", None, Change::Set(json!(false)), None)
        .await;
    assert!(matches!(
        missing,
        Err(DomainError::PreconditionRequired { .. })
    ));

    let read = h
        .base
        .resolve("strict", ScopeTarget::Platform)
        .await
        .expect("resolves");
    assert_eq!(
        read.value,
        json!(true),
        "the stored value is the first writer's"
    );
    assert_eq!(h.audit.operations().len(), 1);
    let _ = first;
}

#[tokio::test]
async fn an_invalid_value_is_refused_with_field_detail_and_nothing_is_stored() {
    let h = WriteHarness::new().await;
    h.declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let admin = actor(h.base.tree.root);
    let refused = h
        .write(
            &admin,
            "strict",
            None,
            Change::Set(json!("not-a-bool")),
            Some("absent"),
        )
        .await;
    assert!(
        matches!(refused, Err(DomainError::Validation { .. })),
        "{refused:?}"
    );
    assert!(h.audit.operations().is_empty());
    assert!(h.published.events.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn the_gates_refuse_in_order() {
    let h = WriteHarness::new().await;
    let strict = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let global = h.declare("flag", scope_class::GLOBAL, json!(false)).await;
    let t = &h.base.tree;

    // Unknown key: not found. Retired: the distinct outcome.
    assert!(matches!(
        h.gate(&actor(t.root), "ghost", None).await,
        Err(DomainError::NotFound { .. })
    ));
    let retired = h
        .declare("gone", scope_class::CASCADING, json!(false))
        .await;
    h.base.retire(retired).await;
    assert!(matches!(
        h.gate(&actor(t.root), "gone", None).await,
        Err(DomainError::Retired { .. })
    ));

    // Outside the subtree, and a standalone descendant: denied.
    assert!(matches!(
        h.gate(&actor(t.a), "strict", Some(t.c)).await,
        Err(DomainError::Unauthorized { .. })
    ));
    assert!(matches!(
        h.gate(&actor(t.a), "strict", Some(t.s)).await,
        Err(DomainError::Unauthorized { .. })
    ));

    // A global setting takes no tenant-scoped value, root included as caller.
    assert!(matches!(
        h.gate(&actor(t.root), "flag", Some(t.a)).await,
        Err(DomainError::Conflict { .. })
    ));
    assert!(h.gate(&actor(t.root), "flag", None).await.is_ok());
    let _ = global;

    // A read-only tenant is refused as a writer; its overridable ancestor
    // writes at it and the value lands at the descendant.
    h.restrict(strict, t.b, TenantAccess::ReadOnly).await;
    assert!(matches!(
        h.gate(&actor(t.b), "strict", None).await,
        Err(DomainError::Unauthorized { .. })
    ));
    let committed = h
        .write(
            &actor(t.a),
            "strict",
            Some(t.b),
            Change::Set(json!(true)),
            Some("absent"),
        )
        .await
        .expect("the ancestor writes");
    assert_eq!(committed.tenant_id, t.b);

    // Hidden from the caller: absent, not forbidden.
    h.restrict(strict, t.c, TenantAccess::Hidden).await;
    assert!(matches!(
        h.gate(&actor(t.c), "strict", None).await,
        Err(DomainError::NotFound { .. })
    ));
}

#[tokio::test]
async fn a_step_up_challenge_is_issued_only_for_a_write_the_caller_may_otherwise_make() {
    // No verifier is bound, so any write that reaches the step-up gate is
    // challenged; the question is which writes reach it.
    let h = WriteHarness::new().await;
    let guarded = h
        .base
        .declare("guarded", scope_class::CASCADING, json!(false))
        .await;
    h.base
        .declare("gflag", scope_class::GLOBAL, json!(false))
        .await;
    let t = &h.base.tree;

    // A target outside the caller's subtree: refused, not challenged — the
    // caller learns nothing about what the setting would have asked of it.
    assert!(matches!(
        h.gate(&actor(t.a), "guarded", Some(t.c)).await,
        Err(DomainError::Unauthorized { .. })
    ));
    // A tenant-scoped write to a global setting: the conflict, not the challenge.
    assert!(matches!(
        h.gate(&actor(t.root), "gflag", Some(t.a)).await,
        Err(DomainError::Conflict { .. })
    ));
    // A read-only tenant: refused as a writer before anything is asked of it.
    h.restrict(guarded, t.b, TenantAccess::ReadOnly).await;
    assert!(matches!(
        h.gate(&actor(t.b), "guarded", None).await,
        Err(DomainError::Unauthorized { .. })
    ));
    // Only a caller entitled to the write is challenged for step-up.
    assert!(matches!(
        h.gate(&actor(t.a), "guarded", None).await,
        Err(DomainError::StepUpRequired { .. })
    ));
}

#[tokio::test]
async fn step_up_is_asked_only_where_the_declaration_requires_it() {
    // No verifier bound: writes needing step-up refuse, others proceed.
    let h = WriteHarness::new().await;
    let needs = h
        .base
        .declare("guarded", scope_class::CASCADING, json!(false))
        .await;
    h.declare("open", scope_class::CASCADING, json!(false))
        .await;
    let root = h.base.tree.root;

    let refused = h.gate(&actor(root), "guarded", None).await;
    match refused {
        Err(DomainError::StepUpRequired {
            reason,
            max_age_seconds,
            ..
        }) => {
            assert_eq!(reason, StepUpRefusal::NotConfigured.code());
            assert_eq!(max_age_seconds, 300);
        }
        other => panic!("expected a step-up refusal, got {other:?}"),
    }
    assert!(h.gate(&actor(root), "open", None).await.is_ok());

    // A service principal is refused before step-up is even consulted, and
    // writes freely where the flag is clear.
    assert!(matches!(
        h.gate(&service_actor(root), "guarded", None).await,
        Err(DomainError::Unauthorized { .. })
    ));
    assert!(h.gate(&service_actor(root), "open", None).await.is_ok());
    let _ = needs;

    // A verifier that accepts lets the interactive caller through; one that
    // refuses names its reason.
    let verified = WriteHarness::with_step_up(Arc::new(FixedStepUp::verified())).await;
    verified
        .base
        .declare("guarded", scope_class::CASCADING, json!(false))
        .await;
    assert!(
        verified
            .gate(&actor(verified.base.tree.root), "guarded", None)
            .await
            .is_ok()
    );
    let stale =
        WriteHarness::with_step_up(Arc::new(FixedStepUp::refusing(StepUpRefusal::Stale))).await;
    stale
        .base
        .declare("guarded", scope_class::CASCADING, json!(false))
        .await;
    assert!(matches!(
        stale
            .gate(&actor(stale.base.tree.root), "guarded", None)
            .await,
        Err(DomainError::StepUpRequired {
            reason: "stale",
            ..
        })
    ));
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
async fn a_person_is_recognised_in_both_vocabularies_and_nothing_else_is() {
    // The authorization design says the GTS type; a deployed realm maps
    // Keycloak's bare `user`. Both are a person: the request reaches the
    // verifier and gets its challenge, never the service-principal denial.
    let h =
        WriteHarness::with_step_up(Arc::new(FixedStepUp::refusing(StepUpRefusal::Missing))).await;
    h.base
        .declare("guarded", scope_class::CASCADING, json!(false))
        .await;
    let root = h.base.tree.root;
    for label in [USER_SUBJECT_TYPE, "user"] {
        let refused = h
            .gate(&actor_labelled(root, Some(label)), "guarded", None)
            .await;
        assert!(
            matches!(
                refused,
                Err(DomainError::StepUpRequired {
                    reason: "missing",
                    ..
                })
            ),
            "{label}: {refused:?}"
        );
    }

    // No label, or any other type — a machine's, an unrelated resource's, or a
    // near miss — is a service principal for step-up: refused before the
    // verifier is consulted. Absence of a label is no evidence of a person.
    for label in [
        None,
        Some("gts.cf.core.security.subject_service.v1~"),
        Some("gts.cf.core.hosts.host.v1~"),
        Some("User"),
    ] {
        let refused = h.gate(&actor_labelled(root, label), "guarded", None).await;
        assert!(
            matches!(refused, Err(DomainError::Unauthorized { .. })),
            "{label:?}: {refused:?}"
        );
    }

    // With a verifier that accepts, the `user`-labelled caller commits.
    let verified = WriteHarness::with_step_up(Arc::new(FixedStepUp::verified())).await;
    verified
        .base
        .declare("guarded", scope_class::CASCADING, json!(false))
        .await;
    let committed = verified
        .write(
            &actor_labelled(verified.base.tree.root, Some("user")),
            "guarded",
            None,
            Change::Set(json!(true)),
            Some("absent"),
        )
        .await
        .expect("a person labelled `user` completes a step-up-gated write");
    assert_eq!(committed.new_value, Some(json!(true)));
}

#[tokio::test]
async fn revert_and_remove_clear_the_row_and_the_scope_falls_back() {
    let h = WriteHarness::new().await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.base.tree;
    let admin = actor(t.root);
    h.base.set(d, t.a, json!(true)).await;
    let own = h
        .write(
            &admin,
            "strict",
            Some(t.b),
            Change::Set(json!(false)),
            Some("absent"),
        )
        .await
        .expect("commits");

    let reverted = h
        .write(&admin, "strict", Some(t.b), Change::Revert, Some(&own.etag))
        .await
        .expect("reverts");
    assert_eq!(reverted.operation, AuditOperation::Revert);
    assert_eq!(
        (reverted.old_value.clone(), reverted.new_value.clone()),
        (Some(json!(false)), None)
    );
    assert_eq!(reverted.etag, "absent");
    let fallback = h
        .base
        .resolve("strict", ScopeTarget::Tenant(t.b))
        .await
        .expect("resolves");
    assert_eq!(
        (fallback.value.clone(), fallback.source),
        (json!(true), EffectiveSource::Inherited)
    );

    // Nothing left to revert: not found, and the ancestor's row is untouched.
    assert!(matches!(
        h.write(&admin, "strict", Some(t.b), Change::Revert, Some("absent"))
            .await,
        Err(DomainError::NotFound { .. })
    ));
    let at_a = h
        .base
        .resolve("strict", ScopeTarget::Tenant(t.a))
        .await
        .expect("resolves");
    assert_eq!(at_a.source, EffectiveSource::OwnOverride);
    assert_eq!(h.audit.operations(), vec!["create", "revert"]);
}

#[tokio::test]
async fn a_valid_re_set_clears_needs_review_and_evicts_the_cache() {
    let h = WriteHarness::new().await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.base.tree;
    h.base.set_flagged(d, t.b, json!("bad")).await;
    let before = h
        .base
        .resolve("strict", ScopeTarget::Tenant(t.b))
        .await
        .expect("resolves");
    assert!(before.own_row.as_ref().is_some_and(|o| o.needs_review));
    let tag = before
        .own_row
        .as_ref()
        .map(|o| o.last_change_at.unix_timestamp_nanos().to_string())
        .expect("own row");

    h.write(
        &actor(t.root),
        "strict",
        Some(t.b),
        Change::Set(json!(true)),
        Some(&tag),
    )
    .await
    .expect("commits");

    assert!(
        h.base
            .cache
            .get(h.base.key("strict").as_str(), t.b)
            .is_none(),
        "evicted at the target"
    );
    let after = h
        .base
        .resolve("strict", ScopeTarget::Tenant(t.b))
        .await
        .expect("resolves");
    assert_eq!(after.source, EffectiveSource::OwnOverride);
    assert!(after.own_row.as_ref().is_some_and(|o| !o.needs_review));
    let conn = h.base.db.conn().expect("connection");
    let row = ValueRepo
        .find_one(&conn, &AccessScope::allow_all(), d, t.b)
        .await
        .expect("lookup")
        .expect("row");
    assert!(!row.needs_review && row.needs_review_detail.is_none());
}

#[tokio::test]
async fn a_secret_write_is_unavailable_while_nothing_is_bound_and_no_plaintext_lands() {
    let h = WriteHarness::new().await;
    let d = h
        .base
        .declare_typed(
            "api_token",
            scope_class::CASCADING,
            json!(""),
            SECRET,
            "secret",
        )
        .await;
    h.clear_step_up_as(d, "secret").await;
    let refused = h
        .write(
            &actor(h.base.tree.root),
            "api_token",
            None,
            Change::Set(json!("hunter2")),
            Some("absent"),
        )
        .await;
    assert!(
        matches!(refused, Err(DomainError::Unavailable { .. })),
        "{refused:?}"
    );
    let conn = h.base.db.conn().expect("connection");
    assert!(
        ValueRepo
            .find_one(&conn, &AccessScope::allow_all(), d, h.base.tree.root)
            .await
            .expect("lookup")
            .is_none()
    );
}

#[tokio::test]
async fn the_impact_walk_counts_only_descendants_the_candidate_would_change() {
    let h = WriteHarness::new().await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.base.tree;
    let conn = h.base.db.conn().expect("connection");
    let declaration = h
        .base
        .resolver
        .find_declaration(&conn, &h.base.key("strict"))
        .await
        .expect("lookup")
        .expect("declared");

    // Setting `true` at `a`: `b` inherits and changes; `s` is standalone and
    // never counted; `c` is a sibling and not below `a` at all.
    let report = h
        .writer
        .impact(
            &conn,
            &declaration,
            ScopeTarget::Tenant(t.a),
            &json!(true),
            None,
        )
        .await
        .expect("walks");
    assert_eq!(
        report
            .changed
            .iter()
            .map(|e| e.tenant_id)
            .collect::<Vec<_>>(),
        vec![t.b]
    );
    assert_eq!(
        (report.total_changed, report.scanned, report.truncated),
        (1, 1, false)
    );

    // An own row at `b` shields it; a candidate equal to the current value
    // changes nothing.
    h.base.set(d, t.b, json!(true)).await;
    h.base.cache.invalidate_key(h.base.key("strict").as_str());
    let shielded = h
        .writer
        .impact(
            &conn,
            &declaration,
            ScopeTarget::Tenant(t.a),
            &json!(true),
            None,
        )
        .await
        .expect("walks");
    assert_eq!(shielded.total_changed, 0);
    let same = h
        .writer
        .impact(
            &conn,
            &declaration,
            ScopeTarget::Platform,
            &json!(false),
            Some(1),
        )
        .await
        .expect("walks");
    assert_eq!(
        same.total_changed, 0,
        "everything already resolves to the candidate"
    );
}

#[tokio::test]
async fn a_record_that_cannot_be_written_rolls_the_value_back() {
    let base = ResolutionHarness::new().await;
    let d = base
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let writer: ValueWriter<
        DeclarationRepo,
        ValueRepo,
        AccessRepo,
        crate::test_support::FailingSink,
        PendingSecretRepo,
    > = ValueWriter::new(
        ValueRepo,
        Arc::clone(&base.resolver),
        Arc::new(GtsTypeValidator::new(resolution_catalogue())),
        crate::test_support::FailingSink,
        Arc::new(FixedStepUp::verified()),
        Arc::new(NoSecretManager),
        PendingSecretRepo,
        Arc::new(RecordingPublisher::default()),
        Arc::new(NoMetrics),
    );
    let writer = Arc::new(writer);
    let actor = WriteActor {
        ctx: SecurityContext::builder()
            .subject_id(Uuid::new_v4())
            .subject_tenant_id(base.tree.root)
            .subject_type(USER_SUBJECT_TYPE)
            .build()
            .expect("context"),
        request_id: "req".to_owned(),
        step_up_token: Some(SecretString::from("t".to_owned())),
        visibility: crate::domain::category::DomainVisibility::Unrestricted,
    };
    let conn = base.db.conn().expect("connection");
    let gated = writer
        .gate(
            &conn,
            &actor,
            &base.key("strict"),
            None,
            StepUpPolicy::Verify,
            StepUpOperation::Set,
        )
        .await
        .expect("gated");
    let staged = writer
        .stage(
            &conn,
            &gated,
            &actor,
            Change::Set(json!(true)),
            StagePrecondition::Judge(Some("absent")),
        )
        .await
        .expect("staged");
    let outcome = base
        .db
        .db()
        .transaction_ref_mapped::<_, Committed, DomainError>(|tx| {
            let writer = Arc::clone(&writer);
            let gated = gated.clone();
            let staged = staged.clone();
            let actor = actor.clone();
            Box::pin(async move {
                writer
                    .commit_in(tx, &gated, &staged, Some("absent"), &actor, Uuid::new_v4())
                    .await
            })
        })
        .await;
    assert!(
        matches!(outcome, Err(DomainError::Unavailable { .. })),
        "{outcome:?}"
    );
    assert!(
        ValueRepo
            .find_one(&conn, &AccessScope::allow_all(), d, base.tree.root)
            .await
            .expect("lookup")
            .is_none(),
        "the value rolled back with its record"
    );
}

async fn declare_secret(h: &WriteHarness) -> Uuid {
    let d = h
        .base
        .declare_typed(
            "api_token",
            scope_class::CASCADING,
            json!(""),
            SECRET,
            "secret",
        )
        .await;
    h.clear_step_up_as(d, "secret").await;
    d
}

/// Every pending row, whatever its expiry.
async fn all_pending(h: &WriteHarness) -> Vec<crate::domain::secrets::pending::PendingSecret> {
    use crate::domain::secrets::pending::PendingSecretRepository;
    let conn = h.base.db.conn().expect("connection");
    crate::infra::storage::pending_secret_repo::PendingSecretRepo
        .list_expired(
            &conn,
            &AccessScope::allow_all(),
            time::OffsetDateTime::now_utc() + time::Duration::days(1),
            1_000,
        )
        .await
        .expect("listing")
}

#[tokio::test]
async fn a_store_that_lands_the_entry_and_loses_the_answer_leaves_a_row_the_sweep_reclaims() {
    let (h, secrets) = WriteHarness::with_secrets().await;
    let d = declare_secret(&h).await;
    let root = h.base.tree.root;

    // The create reaches the store; the answer does not reach us. The write
    // is refused as unavailable — and the entry exists, unknown to anyone.
    secrets.lose_next_answer();
    let err = h
        .write(
            &actor(root),
            "api_token",
            None,
            Change::Set(json!("hunter2")),
            Some("absent"),
        )
        .await
        .expect_err("the answer was lost");
    assert!(matches!(err, DomainError::Unavailable { .. }), "{err:?}");
    let held = secrets.held();
    assert_eq!(held.len(), 1, "the entry landed");

    // What makes it not an orphan: the intent was recorded before the create,
    // as a pending row naming the very reference, for the sweep to reclaim.
    let rows = all_pending(&h).await;
    assert_eq!(rows.len(), 1, "one intent row");
    assert_eq!(rows[0].secret_ref, held[0]);
    assert_eq!((rows[0].declaration_id, rows[0].tenant_id), (d, root));

    // A committed write consumes its row inside the transaction; a write
    // refused on its tag releases both the entry and the row.
    h.write(
        &actor(root),
        "api_token",
        None,
        Change::Set(json!("hunter3")),
        Some("absent"),
    )
    .await
    .expect("stored");
    assert_eq!(all_pending(&h).await.len(), 1, "only the lost one remains");
    let before = secrets.held().len();
    let err = h
        .write(
            &actor(root),
            "api_token",
            None,
            Change::Set(json!("hunter4")),
            Some("stale"),
        )
        .await
        .expect_err("stale tag");
    assert!(
        matches!(err, DomainError::PreconditionFailed { .. }),
        "{err:?}"
    );
    assert_eq!(
        secrets.held().len(),
        before,
        "the refused write's entry is released"
    );
    assert_eq!(all_pending(&h).await.len(), 1, "and its row went with it");
}

#[tokio::test]
async fn a_secret_write_stores_only_the_reference_and_masks_both_images() {
    let (h, secrets) = WriteHarness::with_secrets().await;
    let d = declare_secret(&h).await;
    let root = h.base.tree.root;
    let committed = h
        .write(
            &actor(root),
            "api_token",
            None,
            Change::Set(json!("hunter2")),
            Some("absent"),
        )
        .await
        .expect("stored");
    assert!(committed.released_secret.is_none());

    let conn = h.base.db.conn().expect("connection");
    let row = ValueRepo
        .find_one(&conn, &AccessScope::allow_all(), d, root)
        .await
        .expect("lookup")
        .expect("row");
    assert!(row.value.is_none());
    let reference = row.secret_ref.clone().expect("the row holds the reference");
    assert_eq!(committed.new_value, Some(json!(reference)));
    assert_eq!(
        secrets
            .entries
            .lock()
            .expect("lock")
            .get(&reference)
            .map(String::as_str),
        Some("hunter2")
    );
    {
        let records = h.audit.records.lock().expect("lock");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].post_image, Some(AuditValue::Masked));
        assert!(
            !serde_json::to_string(&*records)
                .expect("json")
                .contains("hunter2")
        );
    }

    // A second set creates a new entry, points the row at it, and releases the
    // superseded one after the commit: one row, one live entry.
    let again = h
        .write(
            &actor(root),
            "api_token",
            None,
            Change::Set(json!("hunter3")),
            Some(&committed.etag),
        )
        .await
        .expect("re-set");
    let newer = again
        .new_value
        .as_ref()
        .and_then(Value::as_str)
        .expect("a reference")
        .to_owned();
    assert_ne!(newer, reference);
    assert_eq!(again.released_secret.as_deref(), Some(reference.as_str()));
    assert_eq!(secrets.held(), vec![newer.clone()]);
    assert_eq!(
        secrets
            .entries
            .lock()
            .expect("lock")
            .get(&newer)
            .map(String::as_str),
        Some("hunter3")
    );
    assert_eq!(*secrets.deleted.lock().expect("lock"), vec![reference]);
}

#[tokio::test]
async fn a_set_refused_on_its_tag_touches_no_entry_and_a_race_releases_the_one_it_made() {
    let (h, secrets) = WriteHarness::with_secrets().await;
    declare_secret(&h).await;
    let root = h.base.tree.root;
    let live = h
        .write(
            &actor(root),
            "api_token",
            None,
            Change::Set(json!("hunter2")),
            Some("absent"),
        )
        .await
        .expect("stored");
    let live_ref = live
        .new_value
        .as_ref()
        .and_then(Value::as_str)
        .expect("a reference")
        .to_owned();
    let stores_after_live = secrets.stores.load(Ordering::SeqCst);

    // A stale tag is judged before the plaintext goes anywhere: no entry is
    // created, so none is released, and the live one is untouched.
    let refused = h
        .write(
            &actor(root),
            "api_token",
            None,
            Change::Set(json!("intruder")),
            Some("absent"),
        )
        .await;
    assert!(
        matches!(refused, Err(DomainError::PreconditionFailed { .. })),
        "{refused:?}"
    );
    assert_eq!(secrets.stores.load(Ordering::SeqCst), stores_after_live);
    assert!(secrets.deleted.lock().expect("lock").is_empty());
    assert_eq!(secrets.held(), vec![live_ref.clone()]);

    // The race the commit's own check exists for: the tag was current when the
    // stage judged it and the row moved before the commit took its lock. The
    // entry the stage created is released and the live one is untouched.
    let gated = h
        .gate(&actor(root), "api_token", None)
        .await
        .expect("gated");
    let staged = {
        let conn = h.base.db.conn().expect("connection");
        h.writer
            .stage(
                &conn,
                &gated,
                &actor(root),
                Change::Set(json!("racer")),
                StagePrecondition::Judge(Some(&live.etag)),
            )
            .await
            .expect("staged while the tag was current")
    };
    assert_eq!(secrets.stores.load(Ordering::SeqCst), stores_after_live + 1);
    let moved = h
        .write(
            &actor(root),
            "api_token",
            None,
            Change::Set(json!("hunter3")),
            Some(&live.etag),
        )
        .await
        .expect("another writer lands first");
    let raced = h
        .commit_gated_staged(&actor(root), gated, staged, Some(&live.etag))
        .await;
    assert!(
        matches!(raced, Err(DomainError::PreconditionFailed { .. })),
        "{raced:?}"
    );
    let moved_ref = moved
        .new_value
        .as_ref()
        .and_then(Value::as_str)
        .expect("a reference")
        .to_owned();
    assert_eq!(secrets.held(), vec![moved_ref.clone()]);
    let deleted = secrets.deleted.lock().expect("lock");
    assert!(
        deleted.iter().any(|r| r != &live_ref && r != &moved_ref),
        "{deleted:?}"
    );
}

#[tokio::test]
async fn removing_a_secret_releases_its_entry_after_the_commit() {
    let (h, secrets) = WriteHarness::with_secrets().await;
    declare_secret(&h).await;
    let root = h.base.tree.root;
    let set = h
        .write(
            &actor(root),
            "api_token",
            None,
            Change::Set(json!("hunter2")),
            Some("absent"),
        )
        .await
        .expect("stored");
    let reference = set
        .new_value
        .as_ref()
        .and_then(Value::as_str)
        .expect("a reference")
        .to_owned();

    let removed = h
        .write(
            &actor(root),
            "api_token",
            None,
            Change::Remove,
            Some(&set.etag),
        )
        .await
        .expect("removed");
    assert_eq!(removed.released_secret.as_deref(), Some(reference.as_str()));
    assert_eq!(
        *secrets.deleted.lock().expect("lock"),
        vec![reference.clone()]
    );
    assert!(
        !secrets
            .entries
            .lock()
            .expect("lock")
            .contains_key(&reference)
    );

    // Set again afterwards: the entry is created anew under the same reference.
    h.write(
        &actor(root),
        "api_token",
        None,
        Change::Set(json!("fresh")),
        Some("absent"),
    )
    .await
    .expect("set again");
    assert_eq!(secrets.held().len(), 1);
    assert!(!secrets.held().contains(&reference));
}

#[tokio::test]
async fn a_store_that_cannot_answer_refuses_the_write_and_nothing_lands() {
    let (h, secrets) = WriteHarness::with_secrets().await;
    let d = declare_secret(&h).await;
    let root = h.base.tree.root;
    secrets.go_down();
    let refused = h
        .write(
            &actor(root),
            "api_token",
            None,
            Change::Set(json!("hunter2")),
            Some("absent"),
        )
        .await;
    assert!(
        matches!(refused, Err(DomainError::Unavailable { .. })),
        "{refused:?}"
    );
    let conn = h.base.db.conn().expect("connection");
    assert!(
        ValueRepo
            .find_one(&conn, &AccessScope::allow_all(), d, root)
            .await
            .expect("lookup")
            .is_none()
    );
    assert!(h.audit.records.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn a_store_that_cannot_release_does_not_fail_the_removal() {
    let (h, secrets) = WriteHarness::with_secrets().await;
    let d = declare_secret(&h).await;
    let root = h.base.tree.root;
    let set = h
        .write(
            &actor(root),
            "api_token",
            None,
            Change::Set(json!("hunter2")),
            Some("absent"),
        )
        .await
        .expect("stored");
    secrets.go_down();
    let removed = h
        .write(
            &actor(root),
            "api_token",
            None,
            Change::Remove,
            Some(&set.etag),
        )
        .await
        .expect("the removal stands");
    assert!(removed.released_secret.is_some());
    let conn = h.base.db.conn().expect("connection");
    assert!(
        ValueRepo
            .find_one(&conn, &AccessScope::allow_all(), d, root)
            .await
            .expect("lookup")
            .is_none()
    );
    assert!(secrets.deleted.lock().expect("lock").is_empty());
}

#[tokio::test]
async fn a_rejection_event_carries_a_code_and_the_diagnostic_stays_in_the_log() {
    // The event may travel further than this process's log does.
    let h = WriteHarness::new().await;
    let internal = DomainError::Internal {
        diagnostic: "postgres at 10.0.0.5:5432 refused the connection".to_owned(),
    };
    let change_set = Uuid::new_v4();
    h.writer
        .after_rejection(
            "k",
            h.base.tree.root,
            &actor(h.base.tree.root),
            &internal,
            change_set,
            None,
        )
        .await;
    let events = h.published.events.lock().expect("lock");
    match events.as_slice() {
        [
            ValueEvent::ChangeFailed {
                reason,
                change_set_id,
                ..
            },
        ] => {
            assert_eq!(reason, "internal");
            assert_eq!(*change_set_id, change_set, "the event names its change set");
        }
        other => panic!("one rejection event expected, got {other:?}"),
    }
}

#[tokio::test]
async fn a_rejection_event_names_the_member_and_rule_of_a_validation_failure_and_no_more() {
    // A validation message may name part of what was submitted — an enum
    // member, a reference, a number — and so may its field, a path into the
    // value whose segments are the keys the caller wrote. The event goes
    // further than the answer did: to the log and to the broker. It carries
    // the member of the request and the rule.
    let h = WriteHarness::new().await;
    let refused = DomainError::Validation {
        field: "value/member".to_owned(),
        code: crate::field::VALUE_NOT_IN_ENUM,
        message: "`jane.doe@example.com` is not a registered member of `staff`".to_owned(),
    };
    h.writer
        .after_rejection(
            "k",
            h.base.tree.root,
            &actor(h.base.tree.root),
            &refused,
            Uuid::new_v4(),
            None,
        )
        .await;
    let events = h.published.events.lock().expect("lock");
    match events.as_slice() {
        [ValueEvent::ChangeFailed { reason, .. }] => {
            assert_eq!(
                reason,
                &format!("validation:value:{}", crate::field::VALUE_NOT_IN_ENUM)
            );
        }
        other => panic!("one rejection event expected, got {other:?}"),
    }
}

/// Every kind of refusal has its code, and none carries the refusal's text:
/// a `detail` or a key written into the error is not written into the event.
#[test]
fn every_refusal_has_a_code_and_carries_none_of_its_text() {
    let said = "jane.doe@example.com".to_owned();
    let refusals = [
        (
            DomainError::Validation {
                field: format!("value/{said}/0"),
                code: crate::field::VALUE_SCHEMA,
                message: said.clone(),
            },
            "validation:value:value_schema",
        ),
        (
            DomainError::Validation {
                field: "value.pending_id".to_owned(),
                code: crate::field::PENDING_SECRET_INVALID,
                message: said.clone(),
            },
            "validation:value:pending_secret_invalid",
        ),
        (
            DomainError::Validation {
                field: "value_type_id".to_owned(),
                code: crate::field::VALUE_TYPE_UNKNOWN,
                message: said.clone(),
            },
            "validation:value_type_id:value_type_unknown",
        ),
        (
            // A field this gear does not list is the request's.
            DomainError::Validation {
                field: said.clone(),
                code: crate::field::VALIDATION,
                message: said.clone(),
            },
            "validation:request:validation",
        ),
        (
            DomainError::PreconditionRequired {
                detail: said.clone(),
            },
            "precondition_required",
        ),
        (
            DomainError::PreconditionFailed {
                detail: said.clone(),
            },
            "precondition_failed",
        ),
        (
            DomainError::Conflict {
                detail: said.clone(),
            },
            "conflict",
        ),
        (
            DomainError::Unauthorized { resource: "value" },
            "not_authorized",
        ),
        (DomainError::Retired { key: said.clone() }, "retired"),
        (
            DomainError::StepUpRequired {
                reason: "stale",
                max_age_seconds: 300,
                acr_values: vec![said.clone()],
            },
            "step_up_required",
        ),
        (DomainError::NotFound { resource: "value" }, "not_found"),
        (
            DomainError::Unavailable {
                detail: said.clone(),
            },
            "unavailable",
        ),
        (DomainError::Internal { diagnostic: said }, "internal"),
    ];
    for (refusal, code) in refusals {
        assert_eq!(refusal.event_reason(), code, "{refusal:?}");
    }
}

/// Grow `count` tenants below `under`, breadth first, `width` children each:
/// a tree, not a chain, so the node count grows while the depth stays small.
fn grow(hierarchy: &FakeHierarchy, under: Uuid, count: usize, width: usize) -> Vec<Uuid> {
    let mut grown = Vec::with_capacity(count);
    let mut frontier = vec![under];
    while grown.len() < count {
        let mut next = Vec::new();
        for parent in &frontier {
            for _ in 0..width {
                if grown.len() == count {
                    break;
                }
                let id = Uuid::new_v4();
                hierarchy.add_tenant(id, *parent);
                grown.push(id);
                next.push(id);
            }
        }
        frontier = next;
    }
    grown
}

#[tokio::test]
async fn the_impact_walk_asks_the_resolver_and_the_database_a_fixed_number_of_times() {
    // The regression that matters: a walk that resolved each descendant on
    // its own cost a tenant-resolver call and two queries per node, so a
    // subtree of a thousand tenants took seconds. The round trips are pinned
    // as counts — one chain, one subtree, one set query — and stay the same
    // when the subtree doubles.
    let (h, recorder) = WriteHarness::recorded().await;
    let d = h
        .declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let t = &h.base.tree;
    let conn = h.base.db.conn().expect("connection");
    let declaration = h
        .base
        .resolver
        .find_declaration(&conn, &h.base.key("strict"))
        .await
        .expect("lookup")
        .expect("declared");
    // Twenty more children of `a`, their four hundred, and eighty under the
    // first four grandchildren. The first child's row shields its subtree —
    // itself, twenty, eighty: a hundred and one; the second child's flagged
    // row shields nothing, so it and its twenty fall through and change.
    let grown = grow(&h.base.hierarchy, t.a, 500, 20);
    let shield = grown[0];
    let mut shielded = h
        .base
        .hierarchy
        .subtree(shield, ImpactReport::NODE_BUDGET)
        .await
        .expect("subtree")
        .order;
    shielded.push(shield);
    assert_eq!(shielded.len(), 101, "the shape the walk is measured on");
    h.base.set(d, shield, json!(false)).await;
    h.base.set_flagged(d, grown[1], json!("bad")).await;

    let walk = |recorder: &QueryRecorder| {
        recorder.clear();
        (
            h.base.hierarchy.chain_calls(),
            h.base.hierarchy.subtree_calls(),
        )
    };
    let before = walk(&recorder);
    let report = h
        .writer
        .impact(
            &conn,
            &declaration,
            ScopeTarget::Tenant(t.a),
            &json!(true),
            None,
        )
        .await
        .expect("walks");
    let asked = (
        h.base.hierarchy.chain_calls() - before.0,
        h.base.hierarchy.subtree_calls() - before.1,
        recorder.total(),
    );
    assert_eq!(
        asked,
        (1, 1, 1),
        "the target's chain, the subtree, one set query over both"
    );
    // `b` and the five hundred grown, less the shielded hundred and one; `s`
    // is standalone and never scanned.
    assert_eq!((report.scanned, report.total_changed), (501, 400));
    assert_eq!(report.changed.len(), ImpactReport::DEFAULT_LIMIT);
    assert!(
        report.truncated,
        "the page cut the list; the budget did not"
    );
    assert!(
        report
            .changed
            .iter()
            .all(|e| !shielded.contains(&e.tenant_id) && e.tenant_id != t.s),
        "{report:?}"
    );
    assert!(
        report.changed.iter().all(|e| e.current == json!(false)),
        "every listed descendant inherits the Schema Default today"
    );

    // Twice the tree, the same three round trips.
    grow(&h.base.hierarchy, t.a, 500, 20);
    let before = walk(&recorder);
    let doubled = h
        .writer
        .impact(
            &conn,
            &declaration,
            ScopeTarget::Tenant(t.a),
            &json!(true),
            None,
        )
        .await
        .expect("walks");
    assert_eq!(
        (
            h.base.hierarchy.chain_calls() - before.0,
            h.base.hierarchy.subtree_calls() - before.1,
            recorder.total(),
        ),
        asked
    );
    assert_eq!((doubled.scanned, doubled.total_changed), (1001, 900));

    // `validate` carries exactly this report.
    let validated = h
        .writer
        .validate(
            TypeReader::Service,
            &conn,
            &declaration,
            ScopeTarget::Tenant(t.a),
            &json!(true),
            ImpactPage::Of(None),
        )
        .await
        .expect("validates");
    assert_eq!(validated.impact, Some(doubled));
    assert!(validated.violations.is_empty());
}

#[tokio::test]
async fn a_walk_the_resolver_never_answers_is_cut_by_the_time_budget() {
    // The node budget bounds what is examined, not how long a dependency may
    // take: a tenant resolver that stops answering used to hold `validate`
    // for as long as it liked. The walk is cut at its time budget and says
    // so — nothing scanned, truncated — and the type check answers.
    let h = WriteHarness::hurried(Duration::from_millis(25)).await;
    h.declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let conn = h.base.db.conn().expect("connection");
    let declaration = h
        .base
        .resolver
        .find_declaration(&conn, &h.base.key("strict"))
        .await
        .expect("lookup")
        .expect("declared");
    h.base
        .hierarchy
        .stall_subtrees
        .store(true, std::sync::atomic::Ordering::SeqCst);

    let report = h
        .writer
        .impact(
            &conn,
            &declaration,
            ScopeTarget::Platform,
            &json!(true),
            None,
        )
        .await
        .expect("answers");
    assert_eq!(
        report,
        ImpactReport {
            changed: Vec::new(),
            total_changed: 0,
            scanned: 0,
            truncated: true,
        }
    );
    let validated = h
        .writer
        .validate(
            TypeReader::Service,
            &conn,
            &declaration,
            ScopeTarget::Platform,
            &json!(true),
            ImpactPage::Of(None),
        )
        .await
        .expect("answers");
    assert!(
        validated
            .impact
            .as_ref()
            .is_some_and(|impact| impact.truncated && impact.scanned == 0),
        "{:?}",
        validated.impact
    );
    assert!(validated.violations.is_empty());
    assert_eq!(validated.effective.value, json!(false));
}

#[tokio::test]
async fn validate_skips_the_impact_walk_when_the_caller_says_so() {
    // A client that fetches the report through `impact` on its own time asks
    // for the type check alone: no report, and no walk behind it.
    let h = WriteHarness::new().await;
    h.declare("strict", scope_class::CASCADING, json!(false))
        .await;
    let conn = h.base.db.conn().expect("connection");
    let declaration = h
        .base
        .resolver
        .find_declaration(&conn, &h.base.key("strict"))
        .await
        .expect("lookup")
        .expect("declared");
    let walks = h.base.hierarchy.subtree_calls();

    let report = h
        .writer
        .validate(
            TypeReader::Service,
            &conn,
            &declaration,
            ScopeTarget::Platform,
            &json!(true),
            ImpactPage::Skipped,
        )
        .await
        .expect("answers");
    assert!(report.impact.is_none());
    assert!(report.violations.is_empty());
    assert_eq!(h.base.hierarchy.subtree_calls(), walks, "no walk was made");

    let carried = h
        .writer
        .validate(
            TypeReader::Service,
            &conn,
            &declaration,
            ScopeTarget::Platform,
            &json!(true),
            ImpactPage::Of(Some(1)),
        )
        .await
        .expect("answers");
    assert!(carried.impact.is_some());
    assert_eq!(h.base.hierarchy.subtree_calls(), walks + 1);
}

/// A setting declared by its own type and stored as `stored`, in a process
/// whose gear publishes that type as `published` now: the declaration and
/// the type agree when the two are the same classification.
async fn type_declared(
    stored: &str,
    published: &str,
) -> (
    WriteHarness,
    Arc<RecordingSecrets>,
    settings_service_sdk::SettingKey,
    Uuid,
) {
    use settings_service_sdk::gts::SETTING_TYPE_BASE_V2;

    use crate::domain::declaration::{DeclarationDraft, DeclarationRepository};
    use crate::infra::process_published_settings::ProcessPublishedSettings;

    let type_id = format!("{SETTING_TYPE_BASE_V2}cf.bss.pricing.gateway.v1~");
    let key = settings_service_sdk::SettingKey::parse(&type_id).expect("a setting key");
    let document = json!({
        "$id": format!("gts://{type_id}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "title": "Gateway",
        "allOf": [{ "$ref": format!("gts://{SETTING_TYPE_BASE_V2}") }],
        "properties": {
            "value": { "type": "object", "properties": { "token": { "type": "string" } } }
        },
        "x-gts-traits": { "scope_class": "global", "data_classification": published }
    });
    let process = Arc::new(ProcessPublishedSettings::from_documents([(
        gts::GtsId::try_new(&type_id).expect("a GTS id"),
        document,
    )]));
    assert!(
        process.unresolved().is_empty(),
        "{:?}",
        process.unresolved()
    );

    let base = ResolutionHarness::new().await;
    let category_id = base.add_category("pricing").await;
    let declaration_id = {
        let conn = base.db.conn().expect("connection");
        DeclarationRepo
            .insert(
                &conn,
                &AccessScope::allow_all(),
                DeclarationDraft {
                    key: key.to_string(),
                    leaf_slug: "gateway".to_owned(),
                    value_type_id: key.to_string(),
                    category_id,
                    default_value: json!({}),
                    scope_class: scope_class::GLOBAL.to_owned(),
                    mode: "standard".to_owned(),
                    requires_step_up: false,
                    anonymous_exposable: false,
                    domain_affinity: None,
                    has_secret_trait: stored == "secret",
                    data_classification: stored.to_owned(),
                    source: "module_contributed".to_owned(),
                    owner_module: Some("cf.bss".to_owned()),
                    licence_feature: None,
                    display_name: None,
                    description: None,
                    created_by: "test".to_owned(),
                },
            )
            .await
            .expect("declaration")
            .id
    };
    let secrets = Arc::new(RecordingSecrets::default());
    let harness = WriteHarness::validating(
        base,
        Arc::new(GtsTypeValidator::new(resolution_catalogue()).with_published_types(process as _)),
        Arc::new(FixedStepUp::refusing(StepUpRefusal::NotConfigured)),
        Arc::clone(&secrets) as Arc<dyn SecretManager>,
        None,
    );
    (harness, secrets, key, declaration_id)
}

impl WriteHarness {
    /// A set of `value` at the root, gated and committed, for a setting named
    /// by its whole key.
    async fn set_at_key(
        &self,
        key: &settings_service_sdk::SettingKey,
        value: Value,
    ) -> Result<Committed, DomainError> {
        self.change_at_key(key, Change::Set(value)).await
    }

    /// `change` at the root, gated and committed, for a setting named by its
    /// whole key.
    async fn change_at_key(
        &self,
        key: &settings_service_sdk::SettingKey,
        change: Change,
    ) -> Result<Committed, DomainError> {
        let actor = actor(self.base.tree.root);
        let gated = {
            let conn = self.base.db.conn().expect("connection");
            self.writer
                .gate(
                    &conn,
                    &actor,
                    key,
                    None,
                    StepUpPolicy::Verify,
                    StepUpOperation::Set,
                )
                .await?
        };
        self.commit_gated(&actor, gated, change, Some("absent"))
            .await
    }
}

#[tokio::test]
async fn a_staged_secret_is_not_adopted_once_the_type_has_left_the_secret_side() {
    // A token lives ten minutes, and a restart falls inside that: the secret
    // was staged under a secret declaration, and the build that came up
    // publishes the type as public. The reference is not filed under a
    // setting whose type no longer agrees with its row.
    let (h, secrets, key, declaration_id) = type_declared("secret", "public").await;

    let refused = h
        .change_at_key(
            &key,
            Change::AdoptSecret {
                secret_ref: "staged-entry".to_owned(),
                pending_id: Uuid::new_v4(),
            },
        )
        .await;

    match refused {
        Err(DomainError::Conflict { detail }) => {
            assert!(detail.starts_with("secretness_changed: "), "{detail}");
        }
        other => panic!("{other:?}"),
    }
    let conn = h.base.db.conn().expect("connection");
    assert!(
        ValueRepo
            .find_one(
                &conn,
                &AccessScope::allow_all(),
                declaration_id,
                h.base.tree.root
            )
            .await
            .expect("lookup")
            .is_none(),
        "no reference is stored"
    );
    assert_eq!(secrets.stores.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_set_is_refused_while_the_declaration_and_its_own_type_disagree_on_secrecy() {
    // The gear's type turned secret under a declaration stored as public: the
    // declaration pass refused the change and left the row. The row alone
    // would send the credential inline, in plaintext.
    for (stored, published) in [("public", "secret"), ("secret", "public")] {
        let (h, secrets, key, declaration_id) = type_declared(stored, published).await;

        let refused = h.set_at_key(&key, json!({ "token": "hunter2" })).await;

        match refused {
            Err(DomainError::Conflict { detail }) => {
                assert!(detail.starts_with("secretness_changed: "), "{detail}");
                assert!(!detail.contains("hunter2"), "{detail}");
            }
            other => panic!("stored {stored}, published {published}: {other:?}"),
        }
        let conn = h.base.db.conn().expect("connection");
        assert!(
            ValueRepo
                .find_one(
                    &conn,
                    &AccessScope::allow_all(),
                    declaration_id,
                    h.base.tree.root
                )
                .await
                .expect("lookup")
                .is_none(),
            "nothing is stored inline"
        );
        assert_eq!(
            secrets.stores.load(Ordering::SeqCst),
            0,
            "and nothing reaches the Secret Manager"
        );
    }
}

#[tokio::test]
async fn a_set_goes_through_while_the_declaration_and_its_own_type_agree() {
    let (h, secrets, key, declaration_id) = type_declared("public", "public").await;
    h.set_at_key(&key, json!({ "token": "plain" }))
        .await
        .expect("the value is taken");
    let conn = h.base.db.conn().expect("connection");
    let row = ValueRepo
        .find_one(
            &conn,
            &AccessScope::allow_all(),
            declaration_id,
            h.base.tree.root,
        )
        .await
        .expect("lookup")
        .expect("the row");
    assert_eq!(row.value, Some(json!({ "token": "plain" })));
    assert_eq!(secrets.stores.load(Ordering::SeqCst), 0);

    let (h, secrets, key, _) = type_declared("secret", "secret").await;
    h.set_at_key(&key, json!({ "token": "hunter2" }))
        .await
        .expect("the secret is taken");
    assert_eq!(secrets.stores.load(Ordering::SeqCst), 1);
}
