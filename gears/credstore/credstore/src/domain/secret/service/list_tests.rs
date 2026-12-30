// Created: 2026-09-11 by Constructor Tech
// Updated: 2026-10-06 by Constructor Tech
//! Unit tests for `Service::list` (ADR-0005/ADR-0004 collection read).

use std::sync::Arc;

use credstore_sdk::{
    CredentialPatch, CredentialStatus, CredentialWrite, Fallback as SdkFallback, InheritanceStatus,
    OwnerId, PatchField, SecretRef, SecretType, SecretValue, SecretWrite, SharingMode, TenantId,
    ValueVersion,
};
use time::OffsetDateTime;
use toolkit_odata::{ODataOrderBy, ODataQuery, OrderKey, SortDir};
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::ports::metrics::{CredStoreMetricsPort, NoopMetrics};
use crate::domain::ports::plugin::PluginSelector;
use crate::domain::resolver::TenantDirectory;
use crate::domain::secret::model::{Fallback, HealFlags, SecretRow, SecretStatus};
use crate::domain::secret::repo::SecretRepo;
use crate::domain::secret::service::{ListSettings, Service};
use crate::domain::secret::test_support::*;

fn key(s: &str) -> SecretRef {
    SecretRef::new(s).expect("valid ref")
}

fn create_only() -> crate::domain::secret::model::PutPrecondition {
    crate::domain::secret::model::PutPrecondition::CreateOnly
}

fn write_typed(sharing: SharingMode, value: &str, type_name: &str) -> CredentialWrite {
    CredentialWrite {
        secret_type: Some(SecretType::from_name(type_name).expect("known type").into()),
        sharing,
        fallback: SdkFallback::Inherit,
        expires_at: None,
        secret: SecretWrite::Set(SecretValue::from(value)),
    }
}

fn write_generic(sharing: SharingMode, value: &str) -> CredentialWrite {
    write_typed(sharing, value, "generic")
}

fn patch_suppress() -> CredentialPatch {
    CredentialPatch {
        secret_type: None,
        sharing: None,
        fallback: Some(SdkFallback::None),
        expires_at: PatchField::Absent,
        secret: PatchField::Null,
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "test builder threading every Service::new dependency plus list settings through"
)]
fn service_with(
    repo: Arc<dyn SecretRepo>,
    plugin: Arc<FakePlugin>,
    dir: Arc<dyn TenantDirectory>,
    enforcer: authz_resolver_sdk::PolicyEnforcer,
    max_limit: u64,
) -> Service {
    Service::new(
        repo,
        dir,
        enforcer,
        Arc::new(FakePluginSelector::new(plugin)) as Arc<dyn PluginSelector>,
        catalog_type_resolver(),
        Arc::new(NoopMetrics),
        ListSettings { max_limit },
    )
}

fn default_service(repo: Arc<dyn SecretRepo>, dir: Arc<dyn TenantDirectory>) -> Service {
    service_with(repo, FakePlugin::new(), dir, mock_enforcer(), 200)
}

/// Like [`service_with`], but with a caller-supplied metrics port (for
/// asserting counters `NoopMetrics` swallows) and the same fixed
/// `max_limit` [`default_service`] uses.
fn service_with_metrics(
    repo: Arc<dyn SecretRepo>,
    plugin: Arc<FakePlugin>,
    dir: Arc<dyn TenantDirectory>,
    enforcer: authz_resolver_sdk::PolicyEnforcer,
    metrics: Arc<dyn CredStoreMetricsPort>,
) -> Service {
    Service::new(
        repo,
        dir,
        enforcer,
        Arc::new(FakePluginSelector::new(plugin)) as Arc<dyn PluginSelector>,
        catalog_type_resolver(),
        metrics,
        ListSettings { max_limit: 200 },
    )
}

/// The reference of a page item, whichever read (metadata or secret) served it.
trait ListedReference {
    fn listed_reference(&self) -> &str;
}

impl ListedReference for credstore_sdk::Credential {
    fn listed_reference(&self) -> &str {
        self.reference.as_ref()
    }
}

impl ListedReference for credstore_sdk::SecretListItem {
    fn listed_reference(&self) -> &str {
        self.reference.as_ref()
    }
}

fn references_of<T: ListedReference>(page: &toolkit_odata::Page<T>) -> Vec<String> {
    page.items
        .iter()
        .map(|i| i.listed_reference().to_owned())
        .collect()
}

fn filter_expr(raw: &str) -> toolkit_odata::ast::Expr {
    toolkit_odata::parse_filter_string(raw)
        .expect("valid OData syntax")
        .into_expr()
}

fn reason_of(err: &DomainError) -> &'static str {
    match err {
        DomainError::InvalidRequest { reason, .. } => reason,
        other => panic!("expected InvalidRequest, got {other:?}"),
    }
}

// ── own / inherited / overridden / suppressed ────────────────

#[tokio::test]
async fn metadata_page_reports_own_inherited_overridden_and_suppressed() {
    let t1 = Uuid::new_v4();
    let t3 = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir_t1 = Arc::new(FakeDir::single(t1));
    let dir_t3 = Arc::new(FakeDir::new(vec![t3, t1]));
    let enforcer = mock_enforcer();
    let svc_t1 = service_with(repo.clone(), plugin.clone(), dir_t1, enforcer.clone(), 200);
    let svc_t3 = service_with(repo.clone(), plugin.clone(), dir_t3, enforcer, 200);

    let owner1 = Uuid::new_v4();
    let ctx1 = make_ctx(owner1, t1);
    let owner3 = Uuid::new_v4();
    let ctx3 = make_ctx(owner3, t3);

    // a-own: only T3 holds a row.
    svc_t3
        .put(
            &ctx3,
            &key("a-own"),
            write_generic(SharingMode::Tenant, "v-a"),
            create_only(),
        )
        .await
        .expect("a-own create");

    // b-inherited: only T1 (shared); T3 holds nothing.
    svc_t1
        .put(
            &ctx1,
            &key("b-inherited"),
            write_generic(SharingMode::Shared, "v-b"),
            create_only(),
        )
        .await
        .expect("b-inherited create");

    // c-overridden: T1 shares, T3 shadows with its own.
    svc_t1
        .put(
            &ctx1,
            &key("c-overridden"),
            write_generic(SharingMode::Shared, "v-c-parent"),
            create_only(),
        )
        .await
        .expect("c-overridden parent create");
    svc_t3
        .put(
            &ctx3,
            &key("c-overridden"),
            write_generic(SharingMode::Tenant, "v-c-own"),
            create_only(),
        )
        .await
        .expect("c-overridden own create");

    // d-suppressed: T1 shares, T3 suppresses.
    svc_t1
        .put(
            &ctx1,
            &key("d-suppressed"),
            write_generic(SharingMode::Shared, "v-d-parent"),
            create_only(),
        )
        .await
        .expect("d-suppressed parent create");
    svc_t3
        .put(
            &ctx3,
            &key("d-suppressed"),
            write_generic(SharingMode::Tenant, "v-d-own"),
            create_only(),
        )
        .await
        .expect("d-suppressed own create");
    let existing = svc_t3
        .get_record(&ctx3, &key("d-suppressed"))
        .await
        .expect("get")
        .expect("own row");
    svc_t3
        .patch(
            &ctx3,
            &key("d-suppressed"),
            patch_suppress(),
            crate::domain::secret::model::WritePrecondition::Version {
                id: existing.own.as_ref().expect("own validator").validator.id,
                version: existing
                    .own
                    .as_ref()
                    .expect("own validator")
                    .validator
                    .version,
            },
        )
        .await
        .expect("suppress");

    let page = svc_t3.list(&ctx3, &ODataQuery::new()).await.expect("list");

    assert_eq!(
        references_of(&page),
        vec!["a-own", "b-inherited", "c-overridden", "d-suppressed"]
    );

    let by_ref = |r: &str| {
        page.items
            .iter()
            .find(|i| i.reference.as_ref() == r)
            .unwrap_or_else(|| panic!("{r} missing from page"))
    };

    let a = by_ref("a-own");
    assert_eq!(a.inheritance, InheritanceStatus::Own);
    assert!(a.own.is_some());
    assert_eq!(
        a.own.as_ref().map(|o| o.status),
        Some(CredentialStatus::Active)
    );

    let b = by_ref("b-inherited");
    assert_eq!(b.inheritance, InheritanceStatus::Inherited);
    assert!(b.own.is_none());
    assert!(b.own.is_none());

    let c = by_ref("c-overridden");
    assert_eq!(c.inheritance, InheritanceStatus::Overridden);
    assert!(c.own.is_some());

    let d = by_ref("d-suppressed");
    assert_eq!(d.inheritance, InheritanceStatus::Suppressed);
    assert!(d.own.is_some());
    assert_eq!(
        d.own.as_ref().map(|o| o.status),
        Some(CredentialStatus::Declared)
    );
}

// ── type clamp / authorization ───────────────────────────────────────────────

#[tokio::test]
async fn a_denied_types_references_never_appear() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::single(tenant));
    let denied_gts = SecretType::from_name("api-key")
        .expect("known")
        .gts_id()
        .to_owned();
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    // Create both credentials under a permissive enforcer: `type_deny_enforcer`
    // denies every action on the api-key type, including the `write`/
    // `write_secret` the create itself would need.
    let svc_setup = service_with(
        repo.clone(),
        plugin.clone(),
        dir.clone(),
        mock_enforcer(),
        200,
    );
    svc_setup
        .put(
            &ctx,
            &key("allowed-generic"),
            write_generic(SharingMode::Tenant, "v1"),
            create_only(),
        )
        .await
        .expect("create generic");
    svc_setup
        .put(
            &ctx,
            &key("denied-api-key"),
            write_typed(SharingMode::Tenant, "v2", "api-key"),
            create_only(),
        )
        .await
        .expect("create api-key");

    let (enforcer, _resolver) = type_deny_enforcer(vec![denied_gts]);
    let svc = service_with(repo, plugin, dir, enforcer, 200);
    let page = svc.list(&ctx, &ODataQuery::new()).await.expect("list");
    assert_eq!(references_of(&page), vec!["allowed-generic"]);
}

#[tokio::test]
async fn reference_in_and_type_eq_clamp_the_result() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let dir = Arc::new(FakeDir::single(tenant));
    let svc = default_service(repo, dir);
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    for (name, type_name) in [("r1", "generic"), ("r2", "generic"), ("r3", "api-key")] {
        svc.put(
            &ctx,
            &key(name),
            write_typed(SharingMode::Tenant, "v", type_name),
            create_only(),
        )
        .await
        .expect("create");
    }

    let by_ref_in = ODataQuery::new().with_filter(filter_expr("reference in ('r1', 'r3')"));
    let page = svc.list(&ctx, &by_ref_in).await.expect("list");
    assert_eq!(references_of(&page), vec!["r1", "r3"]);

    let generic_gts = SecretType::from_name("generic")
        .expect("known")
        .gts_id()
        .to_owned();
    let by_type = ODataQuery::new().with_filter(filter_expr(&format!("type eq '{generic_gts}'")));
    let page = svc.list(&ctx, &by_type).await.expect("list");
    assert_eq!(references_of(&page), vec!["r1", "r2"]);
}

#[tokio::test]
async fn sharing_filter_is_applied_after_reduction() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let dir = Arc::new(FakeDir::single(tenant));
    let svc = default_service(repo, dir);
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    svc.put(
        &ctx,
        &key("shared-one"),
        write_generic(SharingMode::Shared, "v"),
        create_only(),
    )
    .await
    .expect("create shared");
    svc.put(
        &ctx,
        &key("tenant-one"),
        write_generic(SharingMode::Tenant, "v"),
        create_only(),
    )
    .await
    .expect("create tenant");

    let query = ODataQuery::new().with_filter(filter_expr("sharing eq 'shared'"));
    let page = svc.list(&ctx, &query).await.expect("list");
    assert_eq!(references_of(&page), vec!["shared-one"]);
}

#[tokio::test]
async fn full_page_reflects_only_the_permitted_types_step_1_clamp() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::single(tenant));
    let ctx = make_ctx(Uuid::new_v4(), tenant);
    let generic_uuid = SecretType::generic().uuid();
    let api_key_gts = SecretType::from_name("api-key")
        .expect("known")
        .gts_id()
        .to_owned();

    let svc_setup = service_with(
        repo.clone(),
        plugin.clone(),
        dir.clone(),
        mock_enforcer(),
        200,
    );
    for name in ["a1", "a2"] {
        svc_setup
            .put(
                &ctx,
                &key(name),
                write_generic(SharingMode::Tenant, "v"),
                create_only(),
            )
            .await
            .expect("create type A");
    }
    for name in ["b1", "b2", "b3"] {
        svc_setup
            .put(
                &ctx,
                &key(name),
                write_typed(SharingMode::Tenant, "v", "api-key"),
                create_only(),
            )
            .await
            .expect("create type B");
    }

    // Only type A (generic) is permitted.
    let (enforcer, _resolver) = type_deny_enforcer(vec![api_key_gts]);
    let svc = service_with(repo.clone(), plugin, dir, enforcer, 200);
    let page = svc
        .list(&ctx, &ODataQuery::new().with_limit(2))
        .await
        .expect("list");
    assert_eq!(references_of(&page), vec!["a1", "a2"]);
    assert_eq!(page.page_info.next_cursor, None);

    let clamps = repo.list_candidate_references_type_clamps();
    assert_eq!(clamps.len(), 1, "step 1 must run exactly once");
    // The PDP answered the base type once, with a `gts_type_id` constraint
    // covering every catalog type but the denied one; step 1 received exactly
    // that set as its SQL type predicate.
    let clamp = clamps[0].clone().expect("step 1 carries a type predicate");
    assert!(
        clamp.contains(&generic_uuid),
        "permitted type is in the clamp"
    );
    assert!(
        !clamp.contains(&SecretType::from_name("api-key").expect("known").uuid()),
        "denied type is not in the clamp"
    );
}

#[tokio::test]
async fn a_denied_list_is_refused_without_running_step_1() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::single(tenant));
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    let svc_setup = service_with(
        repo.clone(),
        plugin.clone(),
        dir.clone(),
        mock_enforcer(),
        200,
    );
    svc_setup
        .put(
            &ctx,
            &key("only-ref"),
            write_generic(SharingMode::Tenant, "v"),
            create_only(),
        )
        .await
        .expect("create");

    let svc = service_with(repo.clone(), plugin, dir, deny_enforcer(), 200);
    // A full denial is a refusal (403), never an empty page.
    let err = svc
        .list(&ctx, &ODataQuery::new())
        .await
        .expect_err("a denied list is refused");
    assert!(matches!(err, DomainError::AccessDenied { .. }), "{err:?}");
    assert!(
        repo.list_candidate_references_type_clamps().is_empty(),
        "step 1 must not run when nothing is permitted"
    );
}

#[tokio::test]
async fn caller_type_filter_intersects_with_the_pdp_permitted_set() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::single(tenant));
    let ctx = make_ctx(Uuid::new_v4(), tenant);
    let generic_gts = SecretType::generic().gts_id().to_owned();
    let generic_uuid = SecretType::generic().uuid();
    let api_key_gts = SecretType::from_name("api-key")
        .expect("known")
        .gts_id()
        .to_owned();

    let svc_setup = service_with(
        repo.clone(),
        plugin.clone(),
        dir.clone(),
        mock_enforcer(),
        200,
    );
    svc_setup
        .put(
            &ctx,
            &key("a1"),
            write_generic(SharingMode::Tenant, "v"),
            create_only(),
        )
        .await
        .expect("create type A");
    svc_setup
        .put(
            &ctx,
            &key("b1"),
            write_typed(SharingMode::Tenant, "v", "api-key"),
            create_only(),
        )
        .await
        .expect("create type B");

    // The caller's own filter names both types; the PDP permits only A.
    let (enforcer, _resolver) = type_deny_enforcer(vec![api_key_gts.clone()]);
    let svc = service_with(repo.clone(), plugin, dir, enforcer, 200);
    let filter = ODataQuery::new().with_filter(filter_expr(&format!(
        "type in ('{generic_gts}', '{api_key_gts}')"
    )));
    let page = svc.list(&ctx, &filter).await.expect("list");
    assert_eq!(references_of(&page), vec!["a1"]);

    let clamps = repo.list_candidate_references_type_clamps();
    assert_eq!(clamps.len(), 1);
    assert_eq!(
        clamps[0],
        Some(vec![generic_uuid]),
        "the clamp is the caller's filter intersected with the PDP-permitted set"
    );
}

/// The page is empty, not a refusal, when the caller's own filter shares no
/// type with the grant.
#[tokio::test]
async fn a_type_filter_outside_the_grant_gives_an_empty_page() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let dir = Arc::new(FakeDir::single(tenant));
    let ctx = make_ctx(Uuid::new_v4(), tenant);
    default_service(repo.clone(), dir.clone())
        .put(
            &ctx,
            &key("g"),
            write_generic(SharingMode::Tenant, "v"),
            create_only(),
        )
        .await
        .expect("create");

    let generic_gts = SecretType::generic().gts_id().to_owned();
    let filter = ODataQuery::new().with_filter(filter_expr(&format!("type in ('{generic_gts}')")));
    let (enforcer, _resolver) = type_deny_enforcer(vec![generic_gts]);
    let svc = service_with(repo, FakePlugin::new(), dir, enforcer, 200);
    let page = svc.list(&ctx, &filter).await.expect("not a refusal");
    assert!(page.items.is_empty());
    assert_eq!(page.page_info.next_cursor, None);
}

#[tokio::test]
async fn a_winner_of_an_unpermitted_type_is_an_invariant_violation_not_a_denial() {
    let child = Uuid::new_v4();
    let parent = Uuid::new_v4();
    let owner = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::new(vec![child, parent]));
    let ctx = make_ctx(owner, child);

    let denied_type_uuid = SecretType::generic().uuid();
    let denied_gts = SecretType::generic().gts_id().to_owned();
    let permitted_type_uuid = SecretType::from_name("api-key").expect("known").uuid();

    let now = OffsetDateTime::now_utc();
    // Own tenant, active row of the DENIED type — nearer in the chain, so
    // reduction picks it as the winner.
    repo.seed(SecretRow {
        id: Uuid::new_v4(),
        tenant_id: TenantId(child),
        reference: "r".to_owned(),
        sharing: SharingMode::Tenant,
        owner_id: OwnerId(owner),
        status: SecretStatus::Active,
        version: 1,
        updated_at: now,
        secret_type_uuid: denied_type_uuid,
        expires_at: None,
        value_version: Some(ValueVersion::new("1")),
        fallback: Fallback::Inherit,
        heal: HealFlags::default(),
    });
    // Ancestor, shared row of the PERMITTED type — this is what makes the
    // reference a step-1 candidate under the permitted-type clamp.
    repo.seed(SecretRow {
        id: Uuid::new_v4(),
        tenant_id: TenantId(parent),
        reference: "r".to_owned(),
        sharing: SharingMode::Shared,
        owner_id: OwnerId(owner),
        status: SecretStatus::Active,
        version: 1,
        updated_at: now,
        secret_type_uuid: permitted_type_uuid,
        expires_at: None,
        value_version: Some(ValueVersion::new("1")),
        fallback: Fallback::Inherit,
        heal: HealFlags::default(),
    });

    let (enforcer, _resolver) = type_deny_enforcer(vec![denied_gts]);
    let metrics = FakeMetrics::new();
    let svc = service_with_metrics(repo, plugin, dir, enforcer, metrics.clone());

    let page = svc.list(&ctx, &ODataQuery::new()).await.expect("list");
    assert!(
        page.items.is_empty(),
        "the winner's type is not in the permitted set"
    );
    assert_eq!(
        metrics.cross_tenant_denied_count(),
        0,
        "dropping the winner is not a cross-tenant denial"
    );
}

// ── pagination ───────────────────────────────────────────────────────────────

#[tokio::test]
async fn cursor_round_trip_across_two_pages_has_no_duplicates_or_gaps() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let dir = Arc::new(FakeDir::single(tenant));
    let svc = default_service(repo, dir);
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    let names = ["r1", "r2", "r3", "r4", "r5"];
    for name in names {
        svc.put(
            &ctx,
            &key(name),
            write_generic(SharingMode::Tenant, "v"),
            create_only(),
        )
        .await
        .expect("create");
    }

    let mut seen = Vec::new();
    let mut query = ODataQuery::new().with_limit(2);
    loop {
        let page = svc.list(&ctx, &query).await.expect("list");
        seen.extend(references_of(&page));
        match &page.page_info.next_cursor {
            Some(token) => {
                let cursor = toolkit_odata::CursorV1::decode(token).expect("decodable cursor");
                query = ODataQuery::new().with_limit(2).with_cursor(cursor);
            }
            None => break,
        }
        assert!(
            seen.len() <= names.len() + 1,
            "pagination did not terminate"
        );
    }

    assert_eq!(seen, names.to_vec(), "no duplicates, no gaps, in order");
}

#[tokio::test]
async fn orderby_other_than_reference_is_rejected() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let dir = Arc::new(FakeDir::single(tenant));
    let svc = default_service(repo, dir);
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    let query = ODataQuery::new().with_order(ODataOrderBy(vec![OrderKey {
        field: "updated_at".to_owned(),
        dir: SortDir::Asc,
    }]));
    let err = svc.list(&ctx, &query).await.expect_err("must be rejected");
    assert_eq!(reason_of(&err), "INVALID_ORDERBY_FIELD");
}

// ── `secret` selected ───────────────────────────────────────────────────────────────

fn secret_select() -> ODataQuery {
    ODataQuery::new().with_select(vec!["reference".to_owned(), "secret".to_owned()])
}

fn secret_query(filter_raw: &str) -> ODataQuery {
    secret_select().with_filter(filter_expr(filter_raw))
}

#[tokio::test]
async fn secret_selected_item_the_plugin_cannot_read_fails_the_request() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::single(tenant));
    let svc = service_with(repo.clone(), plugin.clone(), dir, mock_enforcer(), 200);
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    for name in ["r1", "r2", "r3"] {
        svc.put(
            &ctx,
            &key(name),
            write_generic(SharingMode::Tenant, "v"),
            create_only(),
        )
        .await
        .expect("create");
    }
    let broken = repo
        .rows()
        .into_iter()
        .find(|r| r.reference == "r2")
        .expect("r2 row");
    plugin.internal_get_for(&broken.store_key());

    let query = secret_query("reference in ('r1', 'r2', 'r3')");
    let err = svc
        .list_secrets(&ctx, &query)
        .await
        .expect_err("a permanent backend read failure fails the whole request");
    assert!(matches!(err, DomainError::Internal { .. }), "{err:?}");
}

#[tokio::test]
async fn secret_selected_item_with_its_version_gone_and_pointer_unmoved_fails_the_request() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::single(tenant));
    let svc = service_with(repo.clone(), plugin.clone(), dir, mock_enforcer(), 200);
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    svc.put(
        &ctx,
        &key("r1"),
        write_generic(SharingMode::Tenant, "v"),
        create_only(),
    )
    .await
    .expect("create");

    plugin.fail_next_gets_with_not_found(1);
    let query = secret_query("reference in ('r1')");
    let err = svc
        .list_secrets(&ctx, &query)
        .await
        .expect_err("the version is gone but the row still names it");
    assert!(matches!(err, DomainError::Internal { .. }), "{err:?}");
    assert_eq!(plugin.get_calls(), 1, "no second get");
}

#[tokio::test]
async fn secret_selected_item_replaced_between_row_query_and_read_is_skipped() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::single(tenant));
    let svc = service_with(repo.clone(), plugin.clone(), dir, mock_enforcer(), 200);
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    for name in ["r1", "r2"] {
        svc.put(
            &ctx,
            &key(name),
            write_generic(SharingMode::Tenant, "v"),
            create_only(),
        )
        .await
        .expect("create");
    }
    let other = repo
        .rows()
        .into_iter()
        .find(|r| r.reference == "r2")
        .expect("r2 row");

    // The first read of r1 finds its version gone; the row re-read then
    // resolves to another record, as after a delete and re-create.
    plugin.fail_next_gets_with_not_found(1);
    repo.redirect_next_resolve_for_get(other.id);
    let page = svc
        .list_secrets(&ctx, &secret_query("reference in ('r1')"))
        .await
        .expect("a record replaced mid-read is skipped, not a failed request");
    assert!(page.items.is_empty(), "{:?}", page.items.len());
}

#[tokio::test]
async fn secret_selected_clamps_to_the_read_secret_permitted_types_and_paginates() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::single(tenant));
    let ctx = make_ctx(Uuid::new_v4(), tenant);
    let api_key_gts = SecretType::from_name("api-key")
        .expect("known")
        .gts_id()
        .to_owned();

    let svc_setup = service_with(
        repo.clone(),
        plugin.clone(),
        dir.clone(),
        mock_enforcer(),
        200,
    );
    for name in ["a1", "a3"] {
        svc_setup
            .put(
                &ctx,
                &key(name),
                write_generic(SharingMode::Tenant, "v-a"),
                create_only(),
            )
            .await
            .expect("create type A");
    }
    for name in ["b1", "b2", "b4"] {
        svc_setup
            .put(
                &ctx,
                &key(name),
                write_typed(SharingMode::Tenant, "v-b", "api-key"),
                create_only(),
            )
            .await
            .expect("create type B");
    }

    // Five references exist, but only the two of type A (`generic`) are
    // permitted: the page boundary and `next_cursor` count those two only,
    // and the denied type's records are never returned.
    let (enforcer, _resolver) = type_deny_enforcer(vec![api_key_gts]);
    let svc = service_with(repo, plugin, dir, enforcer, 200);
    let first = svc
        .list_secrets(&ctx, &secret_select().with_limit(1))
        .await
        .expect("first page");
    assert_eq!(references_of(&first), vec!["a1"]);
    let cursor =
        toolkit_odata::CursorV1::decode(first.page_info.next_cursor.as_deref().expect("next page"))
            .expect("decodable cursor");

    let second = svc
        .list_secrets(&ctx, &secret_select().with_limit(1).with_cursor(cursor))
        .await
        .expect("second page");
    assert_eq!(references_of(&second), vec!["a3"]);
    assert_eq!(second.page_info.next_cursor, None);
}

#[tokio::test]
async fn secret_selected_paginates_with_values_and_honours_orderby() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let dir = Arc::new(FakeDir::single(tenant));
    let svc = default_service(repo, dir);
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    for name in ["r1", "r2", "r3", "r4", "r5"] {
        svc.put(
            &ctx,
            &key(name),
            write_generic(SharingMode::Tenant, &format!("value-{name}")),
            create_only(),
        )
        .await
        .expect("create");
    }

    let walk = |first: ODataQuery| {
        let svc = &svc;
        let ctx = &ctx;
        async move {
            let mut seen = Vec::new();
            let mut query = first;
            loop {
                let page = svc.list_secrets(ctx, &query).await.expect("list");
                assert!(page.items.len() <= 2, "page honours limit");
                for item in &page.items {
                    let value = item.secret.as_ref().expect("secret on every item");
                    assert_eq!(
                        value.as_bytes(),
                        format!("value-{}", item.reference.as_ref()).as_bytes()
                    );
                }
                seen.extend(references_of(&page));
                match &page.page_info.next_cursor {
                    Some(token) => {
                        let cursor =
                            toolkit_odata::CursorV1::decode(token).expect("decodable cursor");
                        query = secret_select().with_limit(2).with_cursor(cursor);
                    }
                    None => break,
                }
                assert!(seen.len() <= 6, "pagination did not terminate");
            }
            seen
        }
    };

    assert_eq!(
        walk(secret_select().with_limit(2)).await,
        ["r1", "r2", "r3", "r4", "r5"]
    );
    let desc = secret_select()
        .with_limit(2)
        .with_order(ODataOrderBy(vec![OrderKey {
            field: "reference".to_owned(),
            dir: SortDir::Desc,
        }]));
    assert_eq!(walk(desc).await, ["r5", "r4", "r3", "r2", "r1"]);
}

#[tokio::test]
async fn secret_selected_rejects_sharing_and_fallback_filters_before_any_pdp_call() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let dir = Arc::new(FakeDir::single(tenant));
    let (enforcer, resolver) = type_recording_enforcer();
    let svc = service_with(repo, FakePlugin::new(), dir, enforcer, 3);
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    // A predicate on an administrative field would disclose it to a caller
    // holding `read_secret` alone.
    for raw in [
        "sharing eq 'tenant'",
        "fallback eq 'none'",
        "reference eq 'r1' and sharing eq 'tenant'",
    ] {
        let err = svc
            .list_secrets(&ctx, &secret_select().with_filter(filter_expr(raw)))
            .await
            .expect_err("administrative filter must be rejected");
        assert!(
            matches!(
                err,
                DomainError::InvalidRequest {
                    field: "$filter",
                    reason: "INVALID_FILTER",
                    ..
                }
            ),
            "{raw}: {err:?}"
        );
    }
    assert!(
        resolver.seen_actions().is_empty(),
        "validation must precede every PDP call"
    );

    // The same `list.max_limit` and reason code as the plain read.
    let err = svc
        .list_secrets(&ctx, &secret_select().with_limit(4))
        .await
        .expect_err("limit above max_limit");
    assert_eq!(reason_of(&err), "INVALID_LIMIT");
}

#[tokio::test]
async fn secret_selected_accepts_type_and_expires_at_filters() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let dir = Arc::new(FakeDir::single(tenant));
    let svc = service_with(repo, FakePlugin::new(), dir, mock_enforcer(), 200);
    let ctx = make_ctx(Uuid::new_v4(), tenant);
    let soon = OffsetDateTime::now_utc() + time::Duration::hours(1);
    let later = OffsetDateTime::now_utc() + time::Duration::hours(48);

    let mut early = write_typed(SharingMode::Private, "v1", "personal-token");
    early.expires_at = Some(soon);
    let mut late = write_typed(SharingMode::Private, "v2", "personal-token");
    late.expires_at = Some(later);
    for (name, write) in [
        ("r1", early),
        ("r2", late),
        ("r3", write_generic(SharingMode::Tenant, "v3")),
    ] {
        svc.put(&ctx, &key(name), write, create_only())
            .await
            .expect("create");
    }

    let token_gts = SecretType::from_name("personal-token")
        .expect("known")
        .gts_id()
        .to_owned();
    let page = svc
        .list_secrets(
            &ctx,
            &secret_select().with_filter(filter_expr(&format!("type eq '{token_gts}'"))),
        )
        .await
        .expect("type filter");
    assert_eq!(references_of(&page), vec!["r1", "r2"]);
    assert!(page.items.iter().all(|i| i.secret.is_some()));

    let cutoff = (OffsetDateTime::now_utc() + time::Duration::hours(24))
        .format(&time::format_description::well_known::Rfc3339)
        .expect("rfc3339");
    let page = svc
        .list_secrets(
            &ctx,
            &secret_select().with_filter(filter_expr(&format!("expires_at le {cutoff}"))),
        )
        .await
        .expect("expires_at filter");
    assert_eq!(references_of(&page), vec!["r1"]);
}

#[tokio::test]
async fn secret_selected_items_carry_values_and_evaluate_read_secret_once_per_type() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::single(tenant));
    let (enforcer, resolver) = type_recording_enforcer();
    let svc = service_with(repo, plugin, dir, enforcer, 200);
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    svc.put(
        &ctx,
        &key("r1"),
        write_generic(SharingMode::Tenant, "value-one"),
        create_only(),
    )
    .await
    .expect("create r1");
    svc.put(
        &ctx,
        &key("r2"),
        write_generic(SharingMode::Tenant, "value-two"),
        create_only(),
    )
    .await
    .expect("create r2");

    let query = secret_query("reference in ('r1', 'r2')");
    let page = svc.list_secrets(&ctx, &query).await.expect("list");

    assert_eq!(page.page_info.next_cursor, None);
    assert_eq!(page.items.len(), 2);
    for item in &page.items {
        let value = item.secret.as_ref().expect("value present");
        let expected = if item.reference.as_ref() == "r1" {
            "value-one"
        } else {
            "value-two"
        };
        assert_eq!(value.as_bytes(), expected.as_bytes());
    }

    // Both `r1`/`r2` share the `generic` type, so `read_secret` is
    // evaluated exactly once for it, not once per item.
    let read_secret_evals = resolver
        .seen_actions()
        .into_iter()
        .filter(|a| a == "read_secret")
        .count();
    assert_eq!(read_secret_evals, 1);
}

#[tokio::test]
async fn secret_selected_omits_items_of_a_refused_type() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::single(tenant));
    let denied_gts = SecretType::from_name("api-key")
        .expect("known")
        .gts_id()
        .to_owned();
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    let svc_setup = service_with(
        repo.clone(),
        plugin.clone(),
        dir.clone(),
        mock_enforcer(),
        200,
    );
    svc_setup
        .put(
            &ctx,
            &key("allowed"),
            write_generic(SharingMode::Tenant, "v-ok"),
            create_only(),
        )
        .await
        .expect("create allowed");
    svc_setup
        .put(
            &ctx,
            &key("denied"),
            write_typed(SharingMode::Tenant, "v-no", "api-key"),
            create_only(),
        )
        .await
        .expect("create denied");

    let (enforcer, _resolver) = type_deny_enforcer(vec![denied_gts]);
    let svc = service_with(repo, plugin, dir, enforcer, 200);
    let query = secret_query("reference in ('allowed', 'denied')");
    let page = svc.list_secrets(&ctx, &query).await.expect("list");
    assert_eq!(references_of(&page), vec!["allowed"]);
    assert_eq!(
        page.items[0].secret.as_ref().expect("value").as_bytes(),
        b"v-ok"
    );
}

#[tokio::test]
async fn secret_selected_collection_is_authorized_by_read_secret_alone() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::single(tenant));
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    let svc_setup = service_with(
        repo.clone(),
        plugin.clone(),
        dir.clone(),
        mock_enforcer(),
        200,
    );
    svc_setup
        .put(
            &ctx,
            &key("r1"),
            write_generic(SharingMode::Tenant, "v1"),
            create_only(),
        )
        .await
        .expect("create r1");

    // `$select=secret` evaluates `read_secret` and not `list`.
    let (enforcer, resolver) = type_recording_enforcer();
    let svc = service_with(repo.clone(), plugin.clone(), dir.clone(), enforcer, 200);
    let query = ODataQuery::new()
        .with_select(vec!["secret".to_owned()])
        .with_filter(filter_expr("reference eq 'r1'"));
    let page = svc.list_secrets(&ctx, &query).await.expect("list");
    assert_eq!(references_of(&page), vec!["r1"]);
    let seen = resolver.seen_actions();
    assert!(seen.contains(&"read_secret".to_owned()));
    assert!(
        !seen.contains(&"list".to_owned()),
        "the collection with secret selected must not evaluate list: {seen:?}"
    );

    // The envelope fields may ride along with `secret`.
    let (enforcer2, resolver2) = type_recording_enforcer();
    let svc2 = service_with(repo, plugin, dir, enforcer2, 200);
    let envelope = ODataQuery::new()
        .with_select(vec![
            "reference".to_owned(),
            "type".to_owned(),
            "expires_at".to_owned(),
            "secret".to_owned(),
        ])
        .with_filter(filter_expr("reference eq 'r1'"));
    let page2 = svc2.list_secrets(&ctx, &envelope).await.expect("list");
    assert_eq!(references_of(&page2), vec!["r1"]);
    assert_eq!(
        page2.items[0].secret.as_ref().expect("value").as_bytes(),
        b"v1"
    );
    let seen2 = resolver2.seen_actions();
    assert!(seen2.contains(&"read_secret".to_owned()));
    assert!(!seen2.contains(&"list".to_owned()), "{seen2:?}");
}

#[tokio::test]
async fn secret_selected_with_a_record_field_is_rejected_before_any_pdp_call() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let dir = Arc::new(FakeDir::single(tenant));
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    let (enforcer, resolver) = type_recording_enforcer();
    let svc = service_with(repo, FakePlugin::new(), dir, enforcer, 200);
    let query = ODataQuery::new().with_select(vec![
        "reference".to_owned(),
        "sharing".to_owned(),
        "secret".to_owned(),
    ]);
    let err = svc
        .list_secrets(&ctx, &query)
        .await
        .expect_err("must reject");
    assert!(matches!(
        err,
        DomainError::InvalidRequest {
            field: "$select",
            reason: "SECRET_SELECT_FIELDS",
            ..
        }
    ));
    assert!(
        resolver.seen_actions().is_empty(),
        "validation must precede every PDP call"
    );
}

// ── `secret` selected: bounded-concurrency value reads ─────────────────────────────

#[tokio::test]
async fn secret_selected_reads_values_with_bounded_concurrency() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::single(tenant));
    let svc = service_with(repo.clone(), plugin.clone(), dir, mock_enforcer(), 200);
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    let refs: Vec<String> = (0..20).map(|i| format!("r{i}")).collect();
    for name in &refs {
        svc.put(
            &ctx,
            &key(name),
            write_generic(SharingMode::Tenant, "v"),
            create_only(),
        )
        .await
        .expect("create");
    }
    // Every value read yields many times, so all reads the fan-out admits
    // enter before the first one finishes: the peak is exactly the limit.
    for row in repo.rows() {
        plugin.set_yields(&row.store_key(), 16);
    }

    let selector = refs
        .iter()
        .map(|r| format!("'{r}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let query = secret_query(&format!("reference in ({selector})"));
    let page = svc.list_secrets(&ctx, &query).await.expect("list");
    assert_eq!(page.items.len(), 20);

    let max = plugin.max_in_flight();
    assert_eq!(
        max, 8,
        "must reach and not exceed SECRET_READ_CONCURRENCY (8), got max={max}"
    );
}

#[tokio::test]
async fn secret_selected_value_reads_preserve_reference_order() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::single(tenant));
    let svc = service_with(repo.clone(), plugin.clone(), dir, mock_enforcer(), 200);
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    let refs: Vec<String> = (0..6).map(|i| format!("r{i}")).collect();
    for name in &refs {
        svc.put(
            &ctx,
            &key(name),
            write_generic(SharingMode::Tenant, name),
            create_only(),
        )
        .await
        .expect("create");
    }
    // Earlier references yield more often than later ones, so completion
    // order inverts reference order; the response must still come back in
    // reference order regardless.
    for row in repo.rows() {
        let idx = refs
            .iter()
            .position(|r| *r == row.reference)
            .expect("known reference");
        let yields = u32::try_from(refs.len() - idx).expect("small") * 4;
        plugin.set_yields(&row.store_key(), yields);
    }

    let selector = refs
        .iter()
        .map(|r| format!("'{r}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let query = secret_query(&format!("reference in ({selector})"));
    let page = svc.list_secrets(&ctx, &query).await.expect("list");

    assert_eq!(references_of(&page), refs);
    for item in &page.items {
        let expected = item.reference.as_ref().to_owned();
        assert_eq!(
            item.secret.as_ref().expect("value present").as_bytes(),
            expected.as_bytes()
        );
    }
}

#[tokio::test]
async fn secret_selected_one_read_failure_fails_the_whole_request() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::single(tenant));
    let svc = service_with(repo.clone(), plugin.clone(), dir, mock_enforcer(), 200);
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    for name in ["r1", "r2", "r3"] {
        svc.put(
            &ctx,
            &key(name),
            write_generic(SharingMode::Tenant, "v"),
            create_only(),
        )
        .await
        .expect("create");
    }
    let failing_row = repo
        .rows()
        .into_iter()
        .find(|r| r.reference == "r2")
        .expect("r2 row");
    plugin.fail_get_for(&failing_row.store_key());

    let query = secret_query("reference in ('r1', 'r2', 'r3')");
    let err = svc
        .list_secrets(&ctx, &query)
        .await
        .expect_err("one backend read failure must fail the whole request");
    assert!(
        matches!(err, DomainError::ServiceUnavailable { .. }),
        "unexpected error: {err:?}"
    );
}

#[tokio::test]
async fn secret_selected_rejected_plugin_credentials_fail_the_request() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::single(tenant));
    let svc = service_with(repo.clone(), plugin.clone(), dir, mock_enforcer(), 200);
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    for name in ["r1", "r2", "r3"] {
        svc.put(
            &ctx,
            &key(name),
            write_generic(SharingMode::Tenant, "v"),
            create_only(),
        )
        .await
        .expect("create");
    }
    let refused_row = repo
        .rows()
        .into_iter()
        .find(|r| r.reference == "r2")
        .expect("r2 row");
    plugin.reject_get_for(&refused_row.store_key());

    let query = secret_query("reference in ('r1', 'r2', 'r3')");
    // The store refusing the plugin's own credentials is an operator fault,
    // not a per-item miss: the request fails (503, no retry hint).
    let err = svc
        .list_secrets(&ctx, &query)
        .await
        .expect_err("request fails");
    assert!(
        matches!(
            err,
            DomainError::ServiceUnavailable {
                retry_after: None,
                ..
            }
        ),
        "got: {err:?}"
    );
}

#[test]
fn odata_errors_map_onto_the_domain_rejection_the_rest_boundary_renders() {
    use toolkit_odata::Error as ODataError;

    use super::map_odata_err;

    let invalid_request = |err: &ODataError| match map_odata_err(err) {
        DomainError::InvalidRequest { field, reason, .. } => (field, reason),
        other => panic!("expected InvalidRequest for {err:?}, got {other:?}"),
    };

    assert_eq!(
        invalid_request(&ODataError::OrderMismatch),
        ("$orderby", "ORDER_MISMATCH")
    );
    assert_eq!(
        invalid_request(&ODataError::FilterMismatch),
        ("$filter", "FILTER_MISMATCH")
    );
    for cursor_err in [
        ODataError::InvalidCursor,
        ODataError::CursorInvalidBase64,
        ODataError::CursorInvalidJson,
        ODataError::CursorInvalidVersion,
        ODataError::CursorInvalidKeys,
        ODataError::CursorInvalidFields,
        ODataError::CursorInvalidDirection,
    ] {
        assert_eq!(
            invalid_request(&cursor_err),
            ("cursor", "INVALID_CURSOR"),
            "{cursor_err:?}"
        );
    }
    assert_eq!(
        invalid_request(&ODataError::InvalidOrderByField("updated_at".to_owned())),
        ("$orderby", "INVALID_ORDERBY_FIELD")
    );
    assert_eq!(
        invalid_request(&ODataError::InvalidFilter("bad".to_owned())),
        ("$filter", "INVALID_FILTER")
    );
    assert_eq!(
        invalid_request(&ODataError::InvalidLimit),
        ("limit", "INVALID_LIMIT")
    );
    assert_eq!(
        invalid_request(&ODataError::OrderWithCursor),
        ("$orderby", "ORDER_WITH_CURSOR")
    );

    // The two the toolkit raises for its own failures, not the caller's:
    // internal, not a 400.
    for internal in [
        ODataError::Db("connection reset".to_owned()),
        ODataError::ParsingUnavailable("parser feature disabled"),
    ] {
        assert!(
            matches!(map_odata_err(&internal), DomainError::Internal { .. }),
            "{internal:?} must map to Internal"
        );
    }
}

// ── expiry applies to the secret, not to the record ─────────────────────────

#[tokio::test]
async fn metadata_list_shows_an_expired_record_with_status_expired() {
    let parent = Uuid::new_v4();
    let child = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir_parent = Arc::new(FakeDir::single(parent));
    let dir_child = Arc::new(FakeDir::new(vec![child, parent]));
    let svc_parent = service_with(
        repo.clone(),
        plugin.clone(),
        dir_parent,
        mock_enforcer(),
        200,
    );
    let svc_child = service_with(repo.clone(), plugin, dir_child, mock_enforcer(), 200);
    let parent_ctx = make_ctx(Uuid::new_v4(), parent);
    let child_ctx = make_ctx(Uuid::new_v4(), child);

    svc_parent
        .put(
            &parent_ctx,
            &key("over"),
            write_generic(SharingMode::Shared, "p"),
            create_only(),
        )
        .await
        .expect("parent shared");
    svc_child
        .put(
            &child_ctx,
            &key("over"),
            write_generic(SharingMode::Tenant, "c"),
            create_only(),
        )
        .await
        .expect("child override");
    svc_parent
        .put(
            &parent_ctx,
            &key("inh"),
            write_generic(SharingMode::Shared, "p"),
            create_only(),
        )
        .await
        .expect("parent shared");
    svc_child
        .put(
            &child_ctx,
            &key("live"),
            write_generic(SharingMode::Tenant, "l"),
            create_only(),
        )
        .await
        .expect("child live");
    for row in repo.rows() {
        let expire = (row.reference == "over" && row.tenant_id == TenantId(child))
            || (row.reference == "inh" && row.tenant_id == TenantId(parent));
        if expire {
            repo.force_expire(row.id);
        }
    }

    let page = svc_child
        .list(&child_ctx, &ODataQuery::new())
        .await
        .expect("list");
    assert_eq!(references_of(&page), vec!["inh", "live", "over"]);
    let by_ref = |name: &str| {
        page.items
            .iter()
            .find(|i| i.reference.as_ref() == name)
            .expect("item")
    };
    // The caller's own expired override: status `expired`, normal validator,
    // still an override (the ancestor's value is not consulted).
    assert_eq!(
        by_ref("over").own.as_ref().map(|o| o.status),
        Some(CredentialStatus::Expired)
    );
    assert_eq!(by_ref("over").inheritance, InheritanceStatus::Overridden);
    assert!(by_ref("over").own.is_some());
    // An expired inherited record: no own row, `expires_at` in the past.
    assert_eq!(by_ref("inh").own.as_ref().map(|o| o.status), None);
    assert_eq!(by_ref("inh").inheritance, InheritanceStatus::Inherited);
    assert!(by_ref("inh").expires_at.expect("expiry") <= OffsetDateTime::now_utc());
    assert_eq!(
        by_ref("live").own.as_ref().map(|o| o.status),
        Some(CredentialStatus::Active)
    );
}

#[tokio::test]
async fn secret_selected_returns_an_expired_item_without_a_secret_and_does_not_fail() {
    let parent = Uuid::new_v4();
    let child = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir_parent = Arc::new(FakeDir::single(parent));
    let dir_child = Arc::new(FakeDir::new(vec![child, parent]));
    let svc_parent = service_with(
        repo.clone(),
        plugin.clone(),
        dir_parent,
        mock_enforcer(),
        200,
    );
    let svc_child = service_with(repo.clone(), plugin, dir_child, mock_enforcer(), 200);
    let parent_ctx = make_ctx(Uuid::new_v4(), parent);
    let child_ctx = make_ctx(Uuid::new_v4(), child);

    // r1 has a parent value and an expired child override; r0 and r2 are live.
    svc_parent
        .put(
            &parent_ctx,
            &key("r1"),
            write_generic(SharingMode::Shared, "parent-value"),
            create_only(),
        )
        .await
        .expect("parent shared");
    for name in ["r0", "r1", "r2"] {
        svc_child
            .put(
                &child_ctx,
                &key(name),
                write_generic(SharingMode::Tenant, name),
                create_only(),
            )
            .await
            .expect("child create");
    }
    let expired = repo
        .rows()
        .into_iter()
        .find(|r| r.reference == "r1" && r.tenant_id == TenantId(child))
        .expect("child r1");
    repo.force_expire(expired.id);

    let query = secret_query("reference in ('r0', 'r1', 'r2')");
    let page = svc_child
        .list_secrets(&child_ctx, &query)
        .await
        .expect("an expired item does not fail the request");

    assert_eq!(references_of(&page), vec!["r0", "r1", "r2"]);
    assert_eq!(
        page.items[0].secret.as_ref().expect("secret").as_bytes(),
        b"r0"
    );
    assert!(
        page.items[1].expires_at.expect("expiry") <= OffsetDateTime::now_utc(),
        "the expired item still reports its expiry"
    );
    assert!(
        page.items[1].secret.is_none(),
        "no secret for the expired item, and never the ancestor's value"
    );
    assert_eq!(
        page.items[2].secret.as_ref().expect("secret").as_bytes(),
        b"r2"
    );
}

#[tokio::test]
async fn secret_selected_with_only_expired_items_returns_them_without_secrets() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let dir = Arc::new(FakeDir::single(tenant));
    let svc = default_service(repo.clone(), dir);
    let ctx = make_ctx(Uuid::new_v4(), tenant);
    svc.put(
        &ctx,
        &key("only"),
        write_generic(SharingMode::Tenant, "v"),
        create_only(),
    )
    .await
    .expect("create");
    repo.force_expire(repo.rows()[0].id);

    let page = svc
        .list_secrets(&ctx, &secret_query("reference eq 'only'"))
        .await
        .expect("list");
    assert_eq!(page.items.len(), 1);
    assert!(page.items[0].expires_at.expect("expiry") <= OffsetDateTime::now_utc());
    assert!(page.items[0].secret.is_none());
}

// ── reference-scoped grants (ADR-0010) ───────────────────────────────────────

#[tokio::test]
async fn listing_omits_non_admitted_references_with_and_without_secret_selected() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::single(tenant));
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    let setup = service_with(
        repo.clone(),
        plugin.clone(),
        dir.clone(),
        mock_enforcer(),
        200,
    );
    for name in ["smtp-password", "other", "third"] {
        setup
            .put(
                &ctx,
                &key(name),
                write_generic(SharingMode::Tenant, name),
                create_only(),
            )
            .await
            .expect("create");
    }

    let svc = service_with(
        repo,
        plugin,
        dir,
        reference_enforcer(&["smtp-password"], None),
        200,
    );
    let page = svc.list(&ctx, &ODataQuery::new()).await.expect("list");
    assert_eq!(references_of(&page), vec!["smtp-password"]);

    let query = secret_query("reference in ('smtp-password', 'other', 'third')");
    let page = svc.list_secrets(&ctx, &query).await.expect("list secrets");
    assert_eq!(references_of(&page), vec!["smtp-password"]);
    assert_eq!(
        page.items[0].secret.as_ref().expect("value").as_bytes(),
        b"smtp-password"
    );
}

// ── the two collection reads are separate privileges ──────────────────────────

#[tokio::test]
async fn list_secrets_under_read_secret_alone_returns_secret_items() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::single(tenant));
    let ctx = make_ctx(Uuid::new_v4(), tenant);
    let expires_at = OffsetDateTime::now_utc() + time::Duration::hours(1);

    let setup = service_with(
        repo.clone(),
        plugin.clone(),
        dir.clone(),
        mock_enforcer(),
        200,
    );
    for name in ["r1", "r2"] {
        let mut write = write_typed(
            SharingMode::Private,
            &format!("value-{name}"),
            "personal-token",
        );
        write.expires_at = Some(expires_at);
        setup
            .put(&ctx, &key(name), write, create_only())
            .await
            .expect("create");
    }

    // A principal holding `read_secret` but not `list`.
    let token_gts = SecretType::from_name("personal-token")
        .expect("known")
        .gts_id()
        .to_owned();
    let (enforcer, _resolver) =
        action_deny_enforcer(token_gts.clone(), crate::domain::authz::actions::LIST);
    let svc = service_with(repo, plugin, dir, enforcer, 200);

    let metadata = svc.list(&ctx, &ODataQuery::new()).await.expect("list");
    assert!(
        metadata.items.is_empty(),
        "the metadata read is clamped away without list"
    );

    let page = svc
        .list_secrets(&ctx, &ODataQuery::new())
        .await
        .expect("the secret read needs read_secret only");
    assert_eq!(references_of(&page), vec!["r1", "r2"]);
    for item in &page.items {
        assert_eq!(item.secret_type, token_gts);
        assert_eq!(
            item.expires_at.map(OffsetDateTime::unix_timestamp),
            Some(expires_at.unix_timestamp())
        );
        assert_eq!(
            item.secret.as_ref().expect("value").as_bytes(),
            format!("value-{}", item.reference.as_ref()).as_bytes()
        );
    }
}

#[tokio::test]
async fn list_secrets_does_not_require_secret_in_select() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let dir = Arc::new(FakeDir::single(tenant));
    let svc = default_service(repo, dir);
    let ctx = make_ctx(Uuid::new_v4(), tenant);
    svc.put(
        &ctx,
        &key("r1"),
        write_generic(SharingMode::Tenant, "v1"),
        create_only(),
    )
    .await
    .expect("create");

    let query = ODataQuery::new().with_select(vec!["reference".to_owned(), "type".to_owned()]);
    let page = svc.list_secrets(&ctx, &query).await.expect("list_secrets");
    assert_eq!(references_of(&page), vec!["r1"]);
    assert_eq!(
        page.items[0].secret.as_ref().expect("value").as_bytes(),
        b"v1"
    );
}

#[tokio::test]
async fn list_with_secret_selected_is_invalid_select_and_reaches_neither_pdp_nor_plugin() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let plugin = FakePlugin::new();
    let dir = Arc::new(FakeDir::single(tenant));
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    let setup = service_with(
        repo.clone(),
        plugin.clone(),
        dir.clone(),
        mock_enforcer(),
        200,
    );
    setup
        .put(
            &ctx,
            &key("r1"),
            write_generic(SharingMode::Tenant, "v1"),
            create_only(),
        )
        .await
        .expect("create");
    let reads_before = plugin.get_calls();

    let (enforcer, resolver) = type_recording_enforcer();
    let svc = service_with(repo, plugin.clone(), dir, enforcer, 200);
    for select in [
        vec!["secret".to_owned()],
        vec!["reference".to_owned(), "secret".to_owned()],
    ] {
        let err = svc
            .list(&ctx, &ODataQuery::new().with_select(select))
            .await
            .expect_err("secret is not selectable on the metadata read");
        assert!(matches!(
            err,
            DomainError::InvalidRequest {
                field: "$select",
                reason: "INVALID_SELECT",
                ..
            }
        ));
    }
    assert!(
        resolver.seen_actions().is_empty(),
        "validation must precede every PDP call"
    );
    assert_eq!(plugin.get_calls(), reads_before, "no value read");
}

#[tokio::test]
async fn list_secrets_with_an_administrative_select_is_secret_select_fields() {
    let tenant = Uuid::new_v4();
    let repo = Arc::new(FakeSecretRepo::new());
    let dir = Arc::new(FakeDir::single(tenant));
    let ctx = make_ctx(Uuid::new_v4(), tenant);

    let (enforcer, resolver) = type_recording_enforcer();
    let svc = service_with(repo, FakePlugin::new(), dir, enforcer, 200);
    let query = ODataQuery::new().with_select(vec!["reference".to_owned(), "sharing".to_owned()]);
    let err = svc
        .list_secrets(&ctx, &query)
        .await
        .expect_err("must reject");
    assert!(matches!(
        err,
        DomainError::InvalidRequest {
            field: "$select",
            reason: "SECRET_SELECT_FIELDS",
            ..
        }
    ));
    assert!(resolver.seen_actions().is_empty());
}
