// Created: 2026-12-30 by Constructor Tech
//! Type-scoped authorization end to end in the service (ADR-0010): the PDP
//! names credential types by GTS type id and the rows hold the UUIDs of a
//! registry that does not derive them from the id ([`OpaqueTypeResolver`]).

use std::sync::Arc;

use authz_resolver_sdk::constraints::{
    EqPredicate, InPredicate, InTenantSubtreePredicate, Predicate,
};
use credstore_sdk::{
    CredentialPatch, CredentialWrite, Fallback as SdkFallback, OwnerId, PatchField, SecretRef,
    SecretType, SecretValue, SecretWrite, SharingMode, TenantId, ValueVersion,
};
use time::OffsetDateTime;
use toolkit_odata::ODataQuery;
use toolkit_security::{SecurityContext, pep_properties};
use uuid::Uuid;

use crate::domain::authz::{GTS_TYPE_ID_PROP, REFERENCE_PROP, SECRET_TYPE_PROP, actions};
use crate::domain::error::DomainError;
use crate::domain::ports::metrics::{Dep, DepOp, Outcome};
use crate::domain::secret::model::{
    Fallback, HealFlags, PutPrecondition, SecretRow, SecretStatus, WritePrecondition,
};
use crate::domain::secret::service::{ListSettings, Service};
use crate::domain::secret::test_support::*;

const UNREGISTERED: &str =
    toolkit_gts::gts_id!("cf.core.credstore.credential.v1~acme.fleet.creds.cluster.v1~");

const ALL_ACTIONS: [&str; 6] = [
    actions::LIST,
    actions::READ,
    actions::WRITE,
    actions::DELETE,
    actions::READ_SECRET,
    actions::WRITE_SECRET,
];

fn key(s: &str) -> SecretRef {
    SecretRef::new(s).expect("valid ref")
}

fn type_a() -> &'static str {
    SecretType::from_name("api-key").expect("known").gts_id()
}

fn type_b() -> &'static str {
    SecretType::generic().gts_id()
}

// ── PDP branches ────────────────────────────────────────────────────────────

fn tenant_is(tenant: Uuid) -> Predicate {
    Predicate::Eq(EqPredicate::new(pep_properties::OWNER_TENANT_ID, tenant))
}

fn type_is(gts_id: &str) -> Predicate {
    Predicate::Eq(EqPredicate::new(GTS_TYPE_ID_PROP, gts_id))
}

fn type_in(gts_ids: &[&str]) -> Predicate {
    Predicate::In(InPredicate::new(GTS_TYPE_ID_PROP, gts_ids.iter().copied()))
}

fn reference_is(reference: &str) -> Predicate {
    Predicate::Eq(EqPredicate::new(REFERENCE_PROP, reference))
}

/// The same branches for every action.
fn all_actions(branches: &[Vec<Predicate>]) -> Vec<(&'static str, Vec<Vec<Predicate>>)> {
    ALL_ACTIONS
        .iter()
        .map(|action| (*action, branches.to_vec()))
        .collect()
}

// ── world ───────────────────────────────────────────────────────────────────

struct World {
    svc: Service,
    repo: Arc<FakeSecretRepo>,
    types: Arc<OpaqueTypeResolver>,
    pdp: Arc<GrantsAuthZResolver>,
    metrics: Arc<FakeMetrics>,
    ctx: SecurityContext,
}

/// `tenant` holding one tenant-shared credential with a secret per
/// `(reference, GTS type id)`, served by a PDP answering `grants`.
fn world(
    tenant: Uuid,
    credentials: &[(&str, &str)],
    grants: &[(&str, Vec<Vec<Predicate>>)],
) -> World {
    let owner = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let types = OpaqueTypeResolver::new();
    for (reference, gts_id) in credentials {
        let mut row = SecretRow {
            id: Uuid::new_v4(),
            tenant_id: TenantId(tenant),
            reference: (*reference).to_owned(),
            sharing: SharingMode::Tenant,
            owner_id: OwnerId(owner),
            status: SecretStatus::Active,
            version: 1,
            updated_at: OffsetDateTime::now_utc(),
            secret_type_uuid: types.uuid_of(gts_id),
            expires_at: None,
            value_version: Some(ValueVersion::new("1")),
            fallback: Fallback::Inherit,
            heal: HealFlags::default(),
        };
        row.value_version = Some(plugin.seed(&row.store_key(), reference.as_bytes()));
        repo.seed(row);
    }
    let (enforcer, pdp) = grants_enforcer(grants);
    let metrics = FakeMetrics::new();
    let svc = Service::new(
        repo.clone(),
        Arc::new(FakeDir::single(tenant)),
        enforcer,
        Arc::new(FakePluginSelector::new(plugin)),
        types.clone(),
        metrics.clone(),
        ListSettings { max_limit: 200 },
    );
    World {
        svc,
        repo,
        types,
        pdp,
        metrics,
        ctx: make_ctx(owner, tenant),
    }
}

impl World {
    fn row(&self, reference: &str) -> Option<SecretRow> {
        self.repo
            .rows()
            .into_iter()
            .find(|r| r.reference == reference)
    }

    async fn delete(&self, reference: &str) -> Result<(), DomainError> {
        self.svc
            .delete(&self.ctx, &key(reference), WritePrecondition::Exists)
            .await
    }

    async fn replace(&self, reference: &str, secret: SecretWrite) -> Result<(), DomainError> {
        let write = CredentialWrite {
            secret_type: None,
            sharing: SharingMode::Tenant,
            fallback: SdkFallback::Inherit,
            expires_at: None,
            secret,
        };
        self.svc
            .put(&self.ctx, &key(reference), write, PutPrecondition::Exists)
            .await
            .map(|_| ())
    }

    async fn patch(&self, reference: &str, patch: CredentialPatch) -> Result<(), DomainError> {
        self.svc
            .patch(&self.ctx, &key(reference), patch, WritePrecondition::Exists)
            .await
            .map(|_| ())
    }

    /// The references among `candidates` whose record and whose secret a point
    /// read serves; both reads must agree.
    async fn readable(&self, candidates: &[&str]) -> Vec<String> {
        let mut out = Vec::new();
        for reference in candidates {
            let k = key(reference);
            let record = self.svc.get_record(&self.ctx, &k).await.expect("record");
            let secret = self.svc.get_secret(&self.ctx, &k).await.expect("secret");
            assert_eq!(record.is_some(), secret.is_some(), "{reference}");
            if record.is_some() {
                out.push((*reference).to_owned());
            }
        }
        out
    }

    /// The references the collection returns, without and with the secret;
    /// both reads must agree.
    async fn listed(&self) -> Vec<String> {
        let records: Vec<String> = self
            .svc
            .list(&self.ctx, &ODataQuery::new())
            .await
            .expect("list")
            .items
            .into_iter()
            .map(|c| c.reference.as_ref().to_owned())
            .collect();
        let select = vec!["reference".to_owned(), "secret".to_owned()];
        let secrets: Vec<String> = self
            .svc
            .list_secrets(&self.ctx, &ODataQuery::new().with_select(select))
            .await
            .expect("list secrets")
            .items
            .into_iter()
            .map(|s| s.reference.as_ref().to_owned())
            .collect();
        assert_eq!(records, secrets);
        records
    }

    /// The outcome of one operation of every kind on `reference`.
    async fn every_operation(
        &self,
        reference: &str,
    ) -> Vec<(&'static str, Result<(), DomainError>)> {
        let k = key(reference);
        vec![
            ("read", self.svc.get_record(&self.ctx, &k).await.map(|_| ())),
            (
                "read_secret",
                self.svc.get_secret(&self.ctx, &k).await.map(|_| ()),
            ),
            (
                "list",
                self.svc
                    .list(&self.ctx, &ODataQuery::new())
                    .await
                    .map(|_| ()),
            ),
            (
                "replace",
                self.replace(reference, SecretWrite::Set(SecretValue::from("v")))
                    .await,
            ),
            ("patch", self.patch(reference, set_secret("v")).await),
            ("delete", self.delete(reference).await),
        ]
    }

    async fn assert_every_operation_denied(&self, reference: &str) {
        for (operation, result) in self.every_operation(reference).await {
            assert!(
                matches!(result, Err(DomainError::AccessDenied { .. })),
                "{operation}: {result:?}"
            );
        }
    }
}

fn no_change() -> CredentialPatch {
    CredentialPatch {
        secret_type: None,
        sharing: None,
        fallback: None,
        expires_at: PatchField::Absent,
        secret: PatchField::Absent,
    }
}

fn set_secret(value: &str) -> CredentialPatch {
    CredentialPatch {
        secret: PatchField::Set(SecretValue::from(value)),
        ..no_change()
    }
}

fn remove_secret() -> CredentialPatch {
    CredentialPatch {
        secret: PatchField::Null,
        ..no_change()
    }
}

fn share() -> CredentialPatch {
    CredentialPatch {
        sharing: Some(SharingMode::Shared),
        ..no_change()
    }
}

// ── one type out of two in the same tenant ──────────────────────────────────

#[tokio::test]
async fn a_role_that_deletes_type_a_deletes_a_and_leaves_b_untouched() {
    let tenant = Uuid::new_v4();
    let w = world(
        tenant,
        &[("a", type_a()), ("b", type_b())],
        &[(
            actions::DELETE,
            vec![vec![tenant_is(tenant), type_is(type_a())]],
        )],
    );
    for gts_id in [type_a(), type_b()] {
        assert_ne!(
            Some(w.types.uuid_of(gts_id)),
            credstore_sdk::types::type_uuid(gts_id),
            "the registry's UUIDs must be opaque for this test to prove anything"
        );
    }
    let b_before = w.row("b").expect("b");

    let refused = w.delete("b").await;
    assert!(matches!(refused, Err(DomainError::NotFound)), "{refused:?}");
    w.delete("a").await.expect("delete a");

    assert!(w.row("a").is_none(), "a is deleted");
    let b_after = w.row("b").expect("b is still there");
    assert_eq!(b_after.id, b_before.id);
    assert_eq!(b_after.version, b_before.version);
    assert_eq!(b_after.value_version, b_before.value_version);
    assert_eq!(w.pdp.calls(), 2, "one evaluation per delete");
}

#[tokio::test]
async fn reads_and_lists_serve_only_the_granted_type() {
    let tenant = Uuid::new_v4();
    let w = world(
        tenant,
        &[("a", type_a()), ("b", type_b())],
        &all_actions(&[vec![tenant_is(tenant), type_in(&[type_a()])]]),
    );
    assert_eq!(w.readable(&["a", "b"]).await, ["a"]);
    assert_eq!(w.listed().await, ["a"]);
}

#[tokio::test]
async fn writes_reach_only_the_granted_type() {
    let tenant = Uuid::new_v4();
    let w = world(
        tenant,
        &[("a", type_a()), ("b", type_b())],
        &all_actions(&[vec![tenant_is(tenant), type_is(type_a())]]),
    );
    let set = || SecretWrite::Set(SecretValue::from("v2"));

    for secret in [set(), SecretWrite::Null] {
        let refused = w.replace("b", secret).await;
        assert!(
            matches!(refused, Err(DomainError::VersionConflict)),
            "{refused:?}"
        );
    }
    for patch in [share(), set_secret("v2"), remove_secret()] {
        let refused = w.patch("b", patch).await;
        assert!(matches!(refused, Err(DomainError::NotFound)), "{refused:?}");
    }
    let b = w.row("b").expect("b");
    assert_eq!((b.version, b.status), (1, SecretStatus::Active));
    assert_eq!(b.sharing, SharingMode::Tenant);

    w.replace("a", set()).await.expect("replace");
    w.patch("a", set_secret("v3")).await.expect("patch secret");
    w.patch("a", remove_secret()).await.expect("remove secret");
    let a = w.row("a").expect("a");
    assert_eq!((a.version, a.status), (4, SecretStatus::Declared));
}

/// Removing a secret by a `null` replace evaluates `write_secret` separately,
/// after the row is found: that decision is translated as well.
#[tokio::test]
async fn a_null_replace_needs_write_secret_on_the_type_of_the_row() {
    let tenant = Uuid::new_v4();
    let on = |gts_id: &str| vec![vec![tenant_is(tenant), type_is(gts_id)]];
    for (secret_grant, permitted) in [(type_a(), true), (type_b(), false)] {
        let w = world(
            tenant,
            &[("a", type_a())],
            &[
                (actions::WRITE, on(type_a())),
                (actions::WRITE_SECRET, on(secret_grant)),
            ],
        );
        let result = w.replace("a", SecretWrite::Null).await;
        let status = w.row("a").expect("a").status;
        if permitted {
            result.expect("remove the secret");
            assert_eq!(status, SecretStatus::Declared);
        } else {
            assert!(
                matches!(result, Err(DomainError::AccessDenied { .. })),
                "{result:?}"
            );
            assert_eq!(status, SecretStatus::Active);
        }
    }
}

// ── the grouping of the grants ──────────────────────────────────────────────

/// `(tenant 1 AND A) OR (tenant 2 AND B)`: independent sets of tenants and
/// types would let a caller of tenant 1 reach B.
#[tokio::test]
async fn a_type_granted_in_another_tenant_is_not_granted_in_the_callers() {
    let (tenant, other) = (Uuid::new_v4(), Uuid::new_v4());
    let w = world(
        tenant,
        &[("a", type_a()), ("b", type_b())],
        &all_actions(&[
            vec![tenant_is(tenant), type_is(type_a())],
            vec![tenant_is(other), type_is(type_b())],
        ]),
    );
    assert_eq!(w.readable(&["a", "b"]).await, ["a"]);
    assert_eq!(w.listed().await, ["a"]);
    let refused = w.delete("b").await;
    assert!(matches!(refused, Err(DomainError::NotFound)), "{refused:?}");
    w.delete("a").await.expect("delete a");
    assert!(w.row("b").is_some());
}

/// `(A AND reference x) OR (reference y)`: neither the type nor the reference
/// may leak from one alternative into the other.
#[tokio::test]
async fn type_and_reference_alternatives_are_not_flattened() {
    let tenant = Uuid::new_v4();
    let grants = all_actions(&[
        vec![tenant_is(tenant), type_is(type_a()), reference_is("x")],
        vec![tenant_is(tenant), reference_is("y")],
    ]);
    for (credentials, admitted) in [
        (
            [
                ("w", type_a()),
                ("x", type_a()),
                ("y", type_b()),
                ("z", type_b()),
            ],
            vec!["x", "y"],
        ),
        (
            [
                ("w", type_a()),
                ("x", type_b()),
                ("y", type_a()),
                ("z", type_b()),
            ],
            vec!["y"],
        ),
    ] {
        let w = world(tenant, &credentials, &grants);
        let all = ["w", "x", "y", "z"];
        assert_eq!(w.readable(&all).await, admitted);
        assert_eq!(w.listed().await, admitted);
        for reference in all {
            let deleted = w.delete(reference).await.is_ok();
            assert_eq!(deleted, admitted.contains(&reference), "{reference}");
        }
    }
}

#[tokio::test]
async fn a_tenant_only_decision_covers_every_type_without_a_registry_call() {
    let tenant = Uuid::new_v4();
    let w = world(
        tenant,
        &[("a", type_a()), ("b", type_b())],
        &all_actions(&[vec![tenant_is(tenant)]]),
    );
    assert_eq!(w.readable(&["a", "b"]).await, ["a", "b"]);
    assert_eq!(w.listed().await, ["a", "b"]);
    assert!(w.types.batches().is_empty());
}

// ── fail closed ─────────────────────────────────────────────────────────────

/// A PDP still answering with the retired UUID-valued `secret_type` loses
/// access; it never gets the whole tenant.
#[tokio::test]
async fn a_decision_on_the_retired_secret_type_property_is_refused() {
    let tenant = Uuid::new_v4();
    let legacy = |uuid: Uuid| {
        vec![
            tenant_is(tenant),
            Predicate::In(InPredicate::new(SECRET_TYPE_PROP, [uuid])),
        ]
    };
    let computed = credstore_sdk::types::type_uuid(type_a()).expect("uuid");
    let w = world(
        tenant,
        &[("a", type_a())],
        &all_actions(&[legacy(computed)]),
    );
    w.assert_every_operation_denied("a").await;
    assert!(w.row("a").is_some());

    // Next to a branch the gear understands, the retired one grants nothing.
    let w = world(
        tenant,
        &[("a", type_a()), ("b", type_b())],
        &all_actions(&[
            legacy(credstore_sdk::types::type_uuid(type_b()).expect("uuid")),
            vec![tenant_is(tenant), type_is(type_a())],
        ]),
    );
    assert_eq!(w.readable(&["a", "b"]).await, ["a"]);
}

#[tokio::test]
async fn an_unusable_type_value_refuses_the_whole_decision() {
    let tenant = Uuid::new_v4();
    let uuid = credstore_sdk::types::type_uuid(type_a())
        .expect("uuid")
        .to_string();
    for value in ["not-a-type", uuid.as_str()] {
        let w = world(
            tenant,
            &[("a", type_a())],
            &all_actions(&[
                vec![tenant_is(tenant), type_in(&[type_a(), value])],
                vec![tenant_is(tenant), type_is(type_a())],
            ]),
        );
        w.assert_every_operation_denied("a").await;
        assert!(w.types.batches().is_empty(), "nothing is resolved");
    }
}

#[tokio::test]
async fn an_unsupported_predicate_on_the_type_is_refused() {
    let tenant = Uuid::new_v4();
    let subtree = Predicate::InTenantSubtree(InTenantSubtreePredicate::new(
        GTS_TYPE_ID_PROP,
        Uuid::new_v4(),
    ));
    let w = world(
        tenant,
        &[("a", type_a())],
        &all_actions(&[vec![tenant_is(tenant), subtree]]),
    );
    w.assert_every_operation_denied("a").await;
}

#[tokio::test]
async fn an_unregistered_type_grants_nothing() {
    let tenant = Uuid::new_v4();
    let w = world(
        tenant,
        &[("a", type_a()), ("b", type_b())],
        &all_actions(&[vec![tenant_is(tenant), type_in(&[UNREGISTERED, type_a()])]]),
    );
    assert_eq!(w.listed().await, ["a"]);

    // Nothing left to grant: refused like a decision with an empty set.
    for predicate in [type_is(UNREGISTERED), type_in(&[])] {
        let w = world(
            tenant,
            &[("a", type_a())],
            &all_actions(&[vec![tenant_is(tenant), predicate]]),
        );
        w.assert_every_operation_denied("a").await;
        assert_eq!(w.metrics.cross_tenant_denied_count(), 0);
    }
}

#[tokio::test]
async fn a_registry_outage_is_503_before_any_lookup_and_not_a_pdp_error() {
    let tenant = Uuid::new_v4();
    let w = world(
        tenant,
        &[("a", type_a())],
        &all_actions(&[vec![tenant_is(tenant), type_is(type_a())]]),
    );
    w.types.fail_type_uuids();
    // `gone` does not exist: a lookup would answer it differently.
    for reference in ["a", "gone"] {
        for (operation, result) in w.every_operation(reference).await {
            assert!(
                matches!(result, Err(DomainError::ServiceUnavailable { .. })),
                "{operation} {reference}: {result:?}"
            );
        }
    }
    assert_eq!(w.repo.resolve_candidates_calls(), 0);
    assert!(w.repo.list_candidate_references_type_clamps().is_empty());
    assert_eq!(w.row("a").expect("a").version, 1);
    let deps = w.metrics.deps();
    assert!(!deps.is_empty());
    assert!(
        deps.iter()
            .all(|d| *d == (Dep::Pdp, DepOp::Evaluate, Outcome::Success)),
        "{deps:?}"
    );
}

/// A create names its type as the resource, so a type constraint is not one
/// the gear offered: it refuses the create instead of being ignored.
#[tokio::test]
async fn a_type_constraint_on_a_create_is_refused() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let (enforcer, _) =
        grants_enforcer(&all_actions(&[vec![tenant_is(tenant), type_is(type_a())]]));
    // The catalog resolver: the write path computes the type's UUID.
    let svc = Service::new(
        repo.clone(),
        Arc::new(FakeDir::single(tenant)),
        enforcer,
        Arc::new(FakePluginSelector::new(FakePlugin::new())),
        catalog_type_resolver(),
        FakeMetrics::new(),
        ListSettings { max_limit: 200 },
    );
    let write = CredentialWrite {
        secret_type: Some(SecretType::from_name("api-key").expect("known").into()),
        sharing: SharingMode::Tenant,
        fallback: SdkFallback::Inherit,
        expires_at: None,
        secret: SecretWrite::Set(SecretValue::from("v")),
    };
    let result = svc
        .put(
            &make_ctx(Uuid::new_v4(), tenant),
            &key("new"),
            write,
            PutPrecondition::CreateOnly,
        )
        .await;
    assert!(
        matches!(result, Err(DomainError::AccessDenied { .. })),
        "{result:?}"
    );
    assert!(repo.rows().is_empty());
}

// ── cost ────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn each_action_costs_one_evaluation_and_one_registry_batch() {
    let tenant = Uuid::new_v4();
    let w = world(
        tenant,
        &[("a", type_a())],
        &all_actions(&[
            vec![tenant_is(tenant), type_in(&[type_a(), type_b()])],
            vec![tenant_is(tenant), type_is(type_a()), reference_is("a")],
        ]),
    );
    w.svc
        .get_record(&w.ctx, &key("a"))
        .await
        .expect("get")
        .expect("found");
    assert_eq!(w.pdp.calls(), 1);
    let batches = w.types.batches();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0], [type_a(), type_b()], "distinct ids only");

    // `write` and `write_secret`.
    w.replace("a", SecretWrite::Set(SecretValue::from("v2")))
        .await
        .expect("replace");
    assert_eq!(w.pdp.calls(), 3);
    assert_eq!(w.types.batches().len(), 3);
}
