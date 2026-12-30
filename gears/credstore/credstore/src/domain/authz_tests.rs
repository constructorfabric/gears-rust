// Created: 2026-10-02 by Constructor Tech
// Updated: 2026-12-30 by Constructor Tech
//! Unit tests for the scope algebra over the tenant and row properties
//! (`secret_type`, `reference`) and for the rewrite of the PDP's GTS type ids
//! into type UUIDs (ADR-0010).

use credstore_sdk::SecretType;
use toolkit_security::{AccessScope, ScopeConstraint, ScopeFilter, ScopeValue, pep_properties};
use uuid::Uuid;

use super::{
    CREDENTIAL_RESOURCE, GTS_TYPE_ID_PROP, PdpScope, REFERENCE_PROP, RowClamp, SECRET_TYPE_PROP,
    credential_type_resource, intersect_scopes, normalize_reference_filters, resolve_type_filters,
    row_clamp, scope_admits_tenant,
};
use crate::domain::error::DomainError;
use crate::domain::secret::test_support::OpaqueTypeResolver;

fn tenant_filter(t: Uuid) -> ScopeFilter {
    ScopeFilter::in_uuids(pep_properties::OWNER_TENANT_ID, vec![t])
}

fn type_filter(types: &[Uuid]) -> ScopeFilter {
    ScopeFilter::in_uuids(SECRET_TYPE_PROP, types.to_vec())
}

fn scope(constraints: Vec<Vec<ScopeFilter>>) -> AccessScope {
    AccessScope::from_constraints(constraints.into_iter().map(ScopeConstraint::new).collect())
}

fn ref_filter(refs: &[&str]) -> ScopeFilter {
    ScopeFilter::r#in(
        REFERENCE_PROP,
        refs.iter()
            .map(|r| toolkit_security::ScopeValue::String((*r).to_owned()))
            .collect(),
    )
}

fn clamp_of(alternatives: Vec<Vec<ScopeFilter>>) -> RowClamp {
    RowClamp::Constraints(alternatives.into_iter().map(ScopeConstraint::new).collect())
}

fn empty() -> RowClamp {
    RowClamp::Constraints(Vec::new())
}

#[test]
fn tenant_only_scope_admits_every_row() {
    let t = Uuid::new_v4();
    let s = scope(vec![vec![tenant_filter(t)]]);
    assert!(scope_admits_tenant(&s, t));
    assert_eq!(row_clamp(&s, t), RowClamp::Any);
    assert!(RowClamp::Any.admits(Uuid::new_v4(), "anything"));
    assert!(!RowClamp::Any.is_empty());
}

#[test]
fn empty_clamp_admits_nothing() {
    assert!(empty().is_empty());
    assert!(!empty().admits(Uuid::new_v4(), "x"));
}

#[test]
fn row_predicates_do_not_affect_the_tenant_gate_but_narrow_the_clamp() {
    let t = Uuid::new_v4();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let s = scope(vec![vec![
        tenant_filter(t),
        type_filter(&[a, b]),
        ref_filter(&["r"]),
    ]]);
    assert!(scope_admits_tenant(&s, t));
    assert!(!scope_admits_tenant(&s, Uuid::new_v4()));
    let clamp = row_clamp(&s, t);
    assert!(clamp.admits(a, "r") && clamp.admits(b, "r"));
    assert!(!clamp.admits(a, "other") && !clamp.admits(Uuid::new_v4(), "r"));
}

#[test]
fn type_only_clamp() {
    let t = Uuid::new_v4();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let clamp = row_clamp(&scope(vec![vec![tenant_filter(t), type_filter(&[a])]]), t);
    assert!(clamp.admits(a, "any") && !clamp.admits(b, "any"));
}

#[test]
fn reference_only_clamp() {
    let t = Uuid::new_v4();
    let clamp = row_clamp(
        &scope(vec![vec![tenant_filter(t), ref_filter(&["smtp-password"])]]),
        t,
    );
    assert!(clamp.admits(Uuid::new_v4(), "smtp-password"));
    assert!(!clamp.admits(Uuid::new_v4(), "other"));
}

#[test]
fn uuid_valued_reference_filters_are_normalised_to_lowercase_strings() {
    let t = Uuid::new_v4();
    let r = Uuid::new_v4();
    let s = scope(vec![vec![
        tenant_filter(t),
        ScopeFilter::in_uuids(REFERENCE_PROP, vec![r]),
    ]]);
    let normalised = normalize_reference_filters(&s);
    let filter = &normalised.constraints()[0].filters()[1];
    assert_eq!(
        filter.values().iter().cloned().collect::<Vec<_>>(),
        vec![toolkit_security::ScopeValue::String(r.to_string())]
    );
    // The tenant filter is untouched.
    assert!(normalised.contains_uuid(pep_properties::OWNER_TENANT_ID, t));

    let eq = scope(vec![vec![
        tenant_filter(t),
        ScopeFilter::eq(REFERENCE_PROP, r),
    ]]);
    let normalised = normalize_reference_filters(&eq);
    assert_eq!(
        normalised.constraints()[0].filters()[1]
            .values()
            .iter()
            .cloned()
            .collect::<Vec<_>>(),
        vec![toolkit_security::ScopeValue::String(r.to_string())]
    );

    // The clamp carries string values only, and admits the lowercase form.
    let clamp = row_clamp(&s, t);
    assert!(clamp.admits(Uuid::new_v4(), &r.to_string()));
    assert!(!clamp.admits(Uuid::new_v4(), &r.to_string().to_uppercase()));
    match clamp.to_scope().constraints()[0].filters()[0]
        .values()
        .iter()
        .next()
    {
        Some(toolkit_security::ScopeValue::String(_)) => {}
        other => panic!("expected a string value, got {other:?}"),
    }
}

#[test]
fn alternatives_are_or_of_ands() {
    let t = Uuid::new_v4();
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    // (type a) OR (type b AND reference x)
    let clamp = row_clamp(
        &scope(vec![
            vec![tenant_filter(t), type_filter(&[a])],
            vec![tenant_filter(t), type_filter(&[b]), ref_filter(&["x"])],
        ]),
        t,
    );
    assert!(clamp.admits(a, "whatever"));
    assert!(clamp.admits(b, "x"));
    assert!(!clamp.admits(b, "y"));
    assert!(!clamp.admits(Uuid::new_v4(), "x"));
}

#[test]
fn mixed_type_or_reference_alternatives() {
    let t = Uuid::new_v4();
    let a = Uuid::new_v4();
    let clamp = row_clamp(
        &scope(vec![
            vec![tenant_filter(t), type_filter(&[a])],
            vec![tenant_filter(t), ref_filter(&["x"])],
        ]),
        t,
    );
    assert!(clamp.admits(a, "y") && clamp.admits(Uuid::new_v4(), "x"));
    assert!(!clamp.admits(Uuid::new_v4(), "y"));
}

#[test]
fn a_constraint_without_a_row_filter_makes_the_clamp_any() {
    let t = Uuid::new_v4();
    let broad = scope(vec![
        vec![tenant_filter(t), type_filter(&[Uuid::new_v4()])],
        vec![tenant_filter(t)],
    ]);
    assert_eq!(row_clamp(&broad, t), RowClamp::Any);
}

#[test]
fn a_constraint_without_a_tenant_filter_never_admits_the_tenant() {
    let t = Uuid::new_v4();
    let s = scope(vec![vec![type_filter(&[Uuid::new_v4()])]]);
    assert!(!scope_admits_tenant(&s, t));
    assert!(row_clamp(&s, t).is_empty());
}

#[test]
fn sibling_filters_below_tenant_granularity_fail_closed() {
    let t = Uuid::new_v4();
    let owner = ScopeFilter::in_uuids(pep_properties::OWNER_ID, vec![Uuid::new_v4()]);
    let s = scope(vec![vec![tenant_filter(t), owner, ref_filter(&["x"])]]);
    assert!(!scope_admits_tenant(&s, t));
    assert!(row_clamp(&s, t).is_empty());
}

#[test]
fn non_uuid_type_values_admit_nothing() {
    let t = Uuid::new_v4();
    let s = scope(vec![vec![
        tenant_filter(t),
        ScopeFilter::r#in(
            SECRET_TYPE_PROP,
            vec![toolkit_security::ScopeValue::String(
                "not-a-uuid".to_owned(),
            )],
        ),
    ]]);
    assert!(!row_clamp(&s, t).admits(Uuid::new_v4(), "x"));
}

#[test]
fn unknown_filter_kind_or_value_kind_fails_closed() {
    let t = Uuid::new_v4();
    let a = Uuid::new_v4();
    // Group filter on a row property: not evaluable in memory.
    let subtree = ScopeFilter::in_group_typed(
        REFERENCE_PROP,
        "gts.x.test.group.v1~",
        vec![Uuid::new_v4().into()],
    );
    let clamp = row_clamp(&scope(vec![vec![tenant_filter(t), subtree]]), t);
    assert!(!clamp.admits(a, "x"));
    // Integer value on the reference property.
    let ints = ScopeFilter::r#in(REFERENCE_PROP, vec![toolkit_security::ScopeValue::Int(1)]);
    let clamp = row_clamp(&scope(vec![vec![tenant_filter(t), ints]]), t);
    assert!(!clamp.admits(a, "1"));
}

#[test]
fn intersecting_scopes_intersects_their_rows() {
    let t = Uuid::new_v4();
    let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let left = scope(vec![vec![tenant_filter(t), type_filter(&[a, b])]]);
    let right = scope(vec![vec![
        tenant_filter(t),
        type_filter(&[b, c]),
        ref_filter(&["x"]),
    ]]);
    let both = intersect_scopes(&left, &right);
    assert!(scope_admits_tenant(&both, t));
    let clamp = row_clamp(&both, t);
    assert!(clamp.admits(b, "x") && !clamp.admits(a, "x") && !clamp.admits(b, "y"));

    assert!(row_clamp(&intersect_scopes(&AccessScope::allow_all(), &left), t).admits(a, "z"));
    assert!(intersect_scopes(&AccessScope::deny_all(), &left).is_deny_all());
}

#[test]
fn clamp_restriction_and_scope_projection() {
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let any_a = RowClamp::Any.restrict_to(Some(&[a]));
    assert!(any_a.admits(a, "x") && !any_a.admits(b, "x"));

    let by_ref = clamp_of(vec![vec![ref_filter(&["x"])], vec![type_filter(&[a, b])]]);
    let narrowed = by_ref.clone().restrict_to(Some(&[b]));
    assert!(narrowed.admits(b, "x") && narrowed.admits(b, "y"));
    assert!(!narrowed.admits(a, "x") && !narrowed.admits(a, "y"));

    assert_eq!(by_ref.clone().restrict_to(None), by_ref);

    assert!(RowClamp::Any.to_scope().is_unconstrained());
    assert!(empty().to_scope().is_deny_all());
    let scope = by_ref.to_scope();
    assert_eq!(scope.constraints().len(), 2);
}

// ── GTS type ids into type UUIDs ────────────────────────────────────────────

const UNREGISTERED: &str =
    toolkit_gts::gts_id!("cf.core.credstore.credential.v1~acme.fleet.creds.cluster.v1~");

fn type_a() -> &'static str {
    SecretType::from_name("api-key").expect("known").gts_id()
}

fn type_b() -> &'static str {
    SecretType::generic().gts_id()
}

fn gts_eq(id: &str) -> ScopeFilter {
    ScopeFilter::eq(GTS_TYPE_ID_PROP, ScopeValue::String(id.to_owned()))
}

fn gts_in(ids: &[&str]) -> ScopeFilter {
    ScopeFilter::r#in(
        GTS_TYPE_ID_PROP,
        ids.iter()
            .map(|id| ScopeValue::String((*id).to_owned()))
            .collect(),
    )
}

#[test]
fn the_pdp_is_offered_the_gts_type_id_and_never_the_internal_property() {
    let existing = CREDENTIAL_RESOURCE.supported_properties();
    assert!(existing.contains(&GTS_TYPE_ID_PROP));
    assert!(!existing.contains(&SECRET_TYPE_PROP));
    let create = credential_type_resource(type_a());
    let create = create.supported_properties();
    assert!(!create.contains(&GTS_TYPE_ID_PROP));
    assert!(!create.contains(&SECRET_TYPE_PROP));
}

#[tokio::test]
async fn type_ids_become_the_registrys_uuids_in_one_batch_and_in_place() {
    let types = OpaqueTypeResolver::new();
    let (a, b) = (types.uuid_of(type_a()), types.uuid_of(type_b()));
    let (t1, t2) = (Uuid::new_v4(), Uuid::new_v4());
    let decided = scope(vec![
        vec![tenant_filter(t1), gts_eq(type_a()), ref_filter(&["x"])],
        vec![gts_in(&[type_b(), type_a()]), tenant_filter(t2)],
        vec![tenant_filter(t2), ref_filter(&["y"])],
    ]);

    let resolved = PdpScope(decided)
        .resolve_types(types.as_ref())
        .await
        .expect("resolved");

    assert_eq!(
        resolved,
        scope(vec![
            vec![tenant_filter(t1), type_filter(&[a]), ref_filter(&["x"])],
            vec![type_filter(&[b, a]), tenant_filter(t2)],
            vec![tenant_filter(t2), ref_filter(&["y"])],
        ])
    );
    let batches = types.batches();
    assert_eq!(batches.len(), 1, "one call for the whole decision");
    assert_eq!(batches[0], [type_a(), type_b()], "each id once");
}

#[tokio::test]
async fn a_decision_without_a_type_is_returned_as_is_without_a_registry_call() {
    let types = OpaqueTypeResolver::new();
    types.fail_type_uuids();
    let t = Uuid::new_v4();
    for decided in [
        scope(vec![vec![tenant_filter(t)]]),
        scope(vec![vec![tenant_filter(t), ref_filter(&["x"])]]),
        // An empty set of types: its branch is already dead.
        scope(vec![
            vec![tenant_filter(t), gts_in(&[])],
            vec![tenant_filter(t), ref_filter(&["x"])],
        ]),
    ] {
        let resolved = PdpScope(decided.clone())
            .resolve_types(types.as_ref())
            .await
            .expect("nothing to resolve");
        assert_eq!(resolved.constraints(), decided.constraints());
    }
    assert!(types.batches().is_empty());
}

#[tokio::test]
async fn an_unregistered_id_leaves_an_in_and_kills_the_branch_of_an_eq() {
    let types = OpaqueTypeResolver::new();
    let a = types.uuid_of(type_a());
    let t = Uuid::new_v4();
    let resolved = resolve_type_filters(
        scope(vec![vec![
            tenant_filter(t),
            gts_in(&[UNREGISTERED, type_a()]),
        ]]),
        types.as_ref(),
    )
    .await
    .expect("resolved");
    assert_eq!(
        resolved,
        scope(vec![vec![tenant_filter(t), type_filter(&[a])]])
    );

    // The dead branch names the only grant of `t`: the live sibling of
    // another tenant must not admit it, and no type filter was dropped.
    let other = Uuid::new_v4();
    for dead in [gts_eq(UNREGISTERED), gts_in(&[UNREGISTERED])] {
        let resolved = resolve_type_filters(
            scope(vec![
                vec![tenant_filter(t), dead],
                vec![tenant_filter(other), gts_eq(type_a())],
            ]),
            types.as_ref(),
        )
        .await
        .expect("resolved");
        assert_eq!(
            resolved.constraints(),
            scope(vec![vec![tenant_filter(other), type_filter(&[a])]]).constraints()
        );
        assert!(!scope_admits_tenant(&resolved, t));
        assert!(row_clamp(&resolved, t).is_empty());
    }
}

#[tokio::test]
async fn a_decision_with_only_unregistered_types_is_refused() {
    let types = OpaqueTypeResolver::new();
    let decided = scope(vec![vec![
        tenant_filter(Uuid::new_v4()),
        gts_eq(UNREGISTERED),
    ]]);
    let resolved = resolve_type_filters(decided.clone(), types.as_ref())
        .await
        .expect("resolved");
    assert!(resolved.is_deny_all());
    let refused = PdpScope(decided).resolve_types(types.as_ref()).await;
    assert!(
        matches!(refused, Err(DomainError::AccessDenied { .. })),
        "{refused:?}"
    );
}

#[tokio::test]
async fn a_type_filter_the_gear_cannot_evaluate_refuses_the_whole_decision() {
    let types = OpaqueTypeResolver::new();
    let t = Uuid::new_v4();
    let instance =
        toolkit_gts::gts_id!("cf.core.credstore.credential.v1~acme.fleet.creds.cluster.v1");
    let in_with = |value: ScopeValue| {
        ScopeFilter::r#in(
            GTS_TYPE_ID_PROP,
            vec![ScopeValue::String(type_a().to_owned()), value],
        )
    };
    for unusable in [
        gts_eq("not-a-type"),
        gts_eq(""),
        // An instance id, a wildcard and another spelling are not type ids.
        gts_eq(instance),
        gts_eq(&format!("{}*", credstore_sdk::CREDENTIAL_RESOURCE_TYPE)),
        gts_eq(&type_a().to_uppercase()),
        in_with(ScopeValue::String("not-a-type".to_owned())),
        in_with(ScopeValue::Uuid(types.uuid_of(type_b()))),
        in_with(ScopeValue::Int(1)),
        in_with(ScopeValue::Bool(true)),
        ScopeFilter::in_group_typed(
            GTS_TYPE_ID_PROP,
            "gts.x.test.group.v1~",
            vec![Uuid::new_v4().into()],
        ),
        ScopeFilter::in_tenant_subtree(GTS_TYPE_ID_PROP, t, true, Vec::new()),
    ] {
        let decided = scope(vec![
            vec![tenant_filter(t), unusable.clone()],
            vec![tenant_filter(t), gts_eq(type_a())],
        ]);
        let refused = PdpScope(decided).resolve_types(types.as_ref()).await;
        assert!(
            matches!(refused, Err(DomainError::AccessDenied { .. })),
            "{unusable:?}: {refused:?}"
        );
    }
    assert!(types.batches().is_empty(), "refused before any resolution");
}

#[tokio::test]
async fn a_registry_failure_is_service_unavailable() {
    let types = OpaqueTypeResolver::new();
    types.fail_type_uuids();
    let decided = scope(vec![
        vec![tenant_filter(Uuid::new_v4()), gts_eq(type_a())],
        vec![tenant_filter(Uuid::new_v4())],
    ]);
    let failed = PdpScope(decided).resolve_types(types.as_ref()).await;
    assert!(
        matches!(failed, Err(DomainError::ServiceUnavailable { .. })),
        "{failed:?}"
    );
}
