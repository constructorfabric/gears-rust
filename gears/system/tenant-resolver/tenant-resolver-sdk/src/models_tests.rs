use serde_json::json;
use toolkit_contract::query::{QueryParams, to_query_string};
use uuid::Uuid;

use super::*;

const ROOT: &str = "00000000-0000-4000-8000-000000000001";
const CHILD: &str = "00000000-0000-4000-8000-000000000002";

fn tid(s: &str) -> TenantId {
    s.parse().unwrap()
}

fn round_trip<T>(value: &T) -> T
where
    T: Serialize + serde::de::DeserializeOwned,
{
    let encoded = to_query_string(value).unwrap().unwrap_or_default();
    serde_html_form::from_str(&encoded).unwrap()
}

#[test]
fn tenant_info_golden_json() {
    let info = TenantInfo::new(tid(CHILD), "child", TenantStatus::Suspended)
        .with_tenant_type("gts.x.y.z.v1~")
        .with_parent_id(tid(ROOT))
        .with_self_managed(true);
    let value = serde_json::to_value(&info).unwrap();
    assert_eq!(
        value,
        json!({
            "id": CHILD,
            "name": "child",
            "status": "suspended",
            "type": "gts.x.y.z.v1~",
            "parent_id": ROOT,
            "self_managed": true,
        })
    );
    assert_eq!(serde_json::from_value::<TenantInfo>(value).unwrap(), info);
}

#[test]
fn tenant_info_requires_the_barrier_flag_but_not_type_or_parent() {
    let mut value = json!({"id": ROOT, "name": "root", "status": "active"});
    assert!(serde_json::from_value::<TenantInfo>(value.clone()).is_err());
    value["self_managed"] = json!(false);
    let info: TenantInfo = serde_json::from_value(value.clone()).unwrap();
    assert_eq!(
        info,
        TenantInfo::new(tid(ROOT), "root", TenantStatus::Active)
    );
    assert_eq!(serde_json::to_value(&info).unwrap(), value);
}

#[test]
fn tenant_ref_golden_json() {
    let tenant_ref = TenantRef::new(tid(CHILD), TenantStatus::Deleted)
        .with_tenant_type("t")
        .with_parent_id(tid(ROOT));
    assert_eq!(
        serde_json::to_value(&tenant_ref).unwrap(),
        json!({"id": CHILD, "status": "deleted", "type": "t", "parent_id": ROOT, "self_managed": false})
    );
    let info = TenantInfo::new(tid(CHILD), "n", TenantStatus::Deleted)
        .with_tenant_type("t")
        .with_parent_id(tid(ROOT));
    assert_eq!(TenantRef::from(&info), tenant_ref);
    assert_eq!(TenantRef::from(info), tenant_ref);
}

#[test]
fn an_unknown_tenant_status_fails_to_decode() {
    assert!(serde_json::from_value::<TenantStatus>(json!("provisioning")).is_err());
    assert!(serde_json::from_value::<TenantStatus>(json!("Active")).is_err());
    assert!(
        serde_json::from_value::<TenantInfo>(
            json!({"id": ROOT, "name": "r", "status": "gone", "self_managed": false})
        )
        .is_err()
    );
}

#[test]
fn tenant_status_smallint_encoding() {
    for &status in TenantStatus::ALL {
        assert_eq!(
            TenantStatus::from_smallint(status.as_smallint()),
            Some(status)
        );
    }
    assert_eq!(TenantStatus::Active.as_smallint(), 1);
    assert_eq!(TenantStatus::Suspended.as_smallint(), 2);
    assert_eq!(TenantStatus::Deleted.as_smallint(), 3);
    assert_eq!(TenantStatus::from_smallint(0), None);
    assert_eq!(TenantStatus::from_smallint(4), None);
}

#[test]
fn barrier_mode_is_snake_case() {
    assert_eq!(
        serde_json::to_value(BarrierMode::Respect).unwrap(),
        json!("respect")
    );
    assert_eq!(
        serde_json::to_value(BarrierMode::Ignore).unwrap(),
        json!("ignore")
    );
    assert!(serde_json::from_value::<BarrierMode>(json!("Ignore")).is_err());
    assert_eq!(BarrierMode::default(), BarrierMode::Respect);
}

#[test]
fn tenant_id_parses_and_converts() {
    let uuid = Uuid::parse_str(ROOT).unwrap();
    assert_eq!(TenantId::from(uuid), tid(ROOT));
    assert_eq!(tid(ROOT).to_string(), ROOT);
    assert!("not-a-uuid".parse::<TenantId>().is_err());
    assert!(TenantId::nil().is_nil());
    assert_eq!(serde_json::to_value(tid(ROOT)).unwrap(), json!(ROOT));
}

#[test]
fn responses_golden_json() {
    let root = TenantInfo::new(tid(ROOT), "root", TenantStatus::Active);
    let root_ref = TenantRef::from(&root);
    let child_ref = TenantRef::new(tid(CHILD), TenantStatus::Active).with_parent_id(tid(ROOT));
    let root_json = json!({"id": ROOT, "name": "root", "status": "active", "self_managed": false});
    let root_ref_json = json!({"id": ROOT, "status": "active", "self_managed": false});
    let child_ref_json =
        json!({"id": CHILD, "status": "active", "parent_id": ROOT, "self_managed": false});

    assert_eq!(
        serde_json::to_value(GetTenantResponse::new(root.clone())).unwrap(),
        json!({"tenant": root_json})
    );
    assert_eq!(
        serde_json::to_value(GetRootTenantResponse::new(root.clone())).unwrap(),
        json!({"tenant": root_json})
    );
    assert_eq!(
        serde_json::to_value(GetTenantsResponse::new(vec![root])).unwrap(),
        json!({"tenants": [root_json]})
    );
    assert_eq!(
        serde_json::to_value(GetAncestorsResponse::new(
            child_ref.clone(),
            vec![root_ref.clone()]
        ))
        .unwrap(),
        json!({"tenant": child_ref_json, "ancestors": [root_ref_json]})
    );
    assert_eq!(
        serde_json::to_value(IsAncestorResponse::new(true)).unwrap(),
        json!({"is_ancestor": true})
    );
    let last = GetDescendantsPage::new(root_ref.clone(), vec![child_ref.clone()], None, 500);
    assert_eq!(
        serde_json::to_value(&last).unwrap(),
        json!({
            "tenant": root_ref_json,
            "items": [child_ref_json],
            "page_info": {"limit": 500},
        })
    );
    let more = GetDescendantsPage::new(
        root_ref,
        vec![child_ref],
        Some(DescendantsCursor::from_token("abc")),
        1,
    );
    assert_eq!(
        serde_json::to_value(&more).unwrap()["page_info"],
        json!({"next_cursor": "abc", "limit": 1})
    );
    let decoded: GetDescendantsPage =
        serde_json::from_value(serde_json::to_value(&more).unwrap()).unwrap();
    assert_eq!(decoded, more);
}

/// A descendants page is a platform page with the starting tenant beside it: a
/// reader of the platform's `items` and `page_info` reads it, and finds no
/// cursor to the previous page.
#[test]
fn a_descendants_page_reads_as_a_platform_page() {
    let child = TenantRef::new(tid(CHILD), TenantStatus::Active).with_parent_id(tid(ROOT));
    let page = GetDescendantsPage::new(
        TenantRef::new(tid(ROOT), TenantStatus::Active),
        vec![child.clone()],
        Some(DescendantsCursor::from_token("abc")),
        7,
    );
    let platform: toolkit::Page<TenantRef> =
        serde_json::from_value(serde_json::to_value(&page).unwrap()).unwrap();
    assert_eq!(platform.items, [child]);
    assert_eq!(platform.page_info.next_cursor.as_deref(), Some("abc"));
    assert_eq!(platform.page_info.prev_cursor, None);
    assert_eq!(platform.page_info.limit, 7);
}

#[test]
fn get_tenants_request_golden_json() {
    let req = GetTenantsRequest::new([tid(ROOT)]).with_status([TenantStatus::Active]);
    assert_eq!(
        serde_json::to_value(&req).unwrap(),
        json!({"ids": [ROOT], "status": ["active"]})
    );
    assert_eq!(
        serde_json::to_value(GetTenantsRequest::new([tid(ROOT)])).unwrap(),
        json!({"ids": [ROOT]})
    );
    let decoded: GetTenantsRequest = serde_json::from_value(json!({"ids": [ROOT]})).unwrap();
    assert_eq!(decoded, GetTenantsRequest::new([tid(ROOT)]));
}

#[cfg(feature = "rest-server")]
#[test]
fn the_largest_lookup_fits_the_server_minimum_exactly() {
    let ids = (1..=MAX_GET_TENANTS_IDS as u128)
        .map(|id| TenantId(Uuid::from_u128(id)))
        .collect::<Vec<_>>();
    let request = GetTenantsRequest::new(ids).with_status(TenantStatus::ALL);
    request.validate().unwrap();
    assert_eq!(
        serde_json::to_vec(&request).unwrap().len(),
        crate::MAX_GET_TENANTS_REQUEST_BYTES
    );
}

#[test]
fn get_tenants_request_bounds() {
    let ids = vec![tid(ROOT); MAX_GET_TENANTS_IDS];
    assert!(GetTenantsRequest::new(ids.clone()).validate().is_ok());
    let mut too_many = ids;
    too_many.push(tid(CHILD));
    let err = GetTenantsRequest::new(too_many).validate().unwrap_err();
    assert!(
        matches!(err, CanonicalError::InvalidArgument { .. }),
        "{err:?}"
    );
    assert!(format!("{err:?}").contains("TOO_MANY_IDS"));

    let all = GetTenantsRequest::new([tid(ROOT)]).with_status(TenantStatus::ALL);
    assert!(all.validate().is_ok());
    let repeated = GetTenantsRequest::new([tid(ROOT)])
        .with_status([TenantStatus::Active, TenantStatus::Active]);
    let err = repeated.validate().unwrap_err();
    assert!(format!("{err:?}").contains("DUPLICATE_STATUS"), "{err:?}");
}

#[test]
fn ancestry_request_requires_both_ids_and_defaults_to_respect() {
    let ids = json!({"ancestor_id": ROOT, "descendant_id": CHILD});
    let req = IsAncestorRequest::new(tid(ROOT), tid(CHILD));
    assert_eq!(req.barrier_mode, BarrierMode::Respect);
    assert_eq!(
        serde_json::from_value::<IsAncestorRequest>(ids).unwrap(),
        req
    );
    let ignore = req.with_barrier_mode(BarrierMode::Ignore);
    let body = json!({"ancestor_id": ROOT, "descendant_id": CHILD, "barrier_mode": "ignore"});
    assert_eq!(serde_json::to_value(&ignore).unwrap(), body);
    assert_eq!(
        serde_json::from_value::<IsAncestorRequest>(body).unwrap(),
        ignore
    );
    for incomplete in [
        json!({"ancestor_id": ROOT}),
        json!({"descendant_id": CHILD}),
    ] {
        assert!(serde_json::from_value::<IsAncestorRequest>(incomplete).is_err());
    }
}

#[test]
fn options_defaults_through_accessors() {
    assert_eq!(
        GetAncestorsOptions::new().barrier_mode(),
        BarrierMode::Respect
    );
    let opts = GetDescendantsOptions::new();
    assert!(opts.status().is_empty());
    assert_eq!(opts.barrier_mode(), BarrierMode::Respect);
    assert_eq!(opts.max_depth(), None);
    assert_eq!(opts.limit(), DEFAULT_DESCENDANTS_LIMIT);
    assert_eq!(opts.cursor(), None);

    let opts = GetDescendantsOptions::new()
        .with_status([TenantStatus::Suspended])
        .with_barrier_mode(BarrierMode::Ignore)
        .with_max_depth(3)
        .with_limit(7)
        .with_cursor(DescendantsCursor::from_token("c"));
    assert_eq!(opts.status(), [TenantStatus::Suspended]);
    assert_eq!(opts.barrier_mode(), BarrierMode::Ignore);
    assert_eq!(opts.max_depth(), Some(3));
    assert_eq!(opts.limit(), 7);
    assert_eq!(opts.cursor().map(DescendantsCursor::as_str), Some("c"));
}

#[test]
fn empty_options_encode_to_no_query_string() {
    assert_eq!(to_query_string(&GetTenantOptions::new()).unwrap(), None);
    assert_eq!(to_query_string(&GetRootTenantOptions::new()).unwrap(), None);
    assert_eq!(to_query_string(&GetAncestorsOptions::new()).unwrap(), None);
    assert_eq!(
        to_query_string(&GetDescendantsOptions::new()).unwrap(),
        None
    );
}

#[test]
fn options_round_trip_through_the_query_string() {
    for opts in [
        GetAncestorsOptions::new(),
        GetAncestorsOptions::new().with_barrier_mode(BarrierMode::Ignore),
    ] {
        assert_eq!(round_trip(&opts), opts);
    }
    assert_eq!(
        round_trip(&GetTenantOptions::new()),
        GetTenantOptions::new()
    );
    assert_eq!(
        round_trip(&GetRootTenantOptions::new()),
        GetRootTenantOptions::new()
    );
    for opts in [
        GetDescendantsOptions::new(),
        GetDescendantsOptions::new().with_status([TenantStatus::Active]),
        GetDescendantsOptions::new()
            .with_status([TenantStatus::Active, TenantStatus::Deleted])
            .with_barrier_mode(BarrierMode::Ignore)
            .with_max_depth(2)
            .with_limit(10)
            .with_cursor(DescendantsCursor::from_token("AQ-_x")),
    ] {
        assert_eq!(round_trip(&opts), opts);
    }
}

#[test]
fn repeated_status_keys_decode_as_a_list() {
    let opts: GetDescendantsOptions =
        serde_html_form::from_str("status=active&status=suspended&barrier_mode=ignore").unwrap();
    assert_eq!(
        opts.status(),
        [TenantStatus::Active, TenantStatus::Suspended]
    );
    assert_eq!(opts.barrier_mode(), BarrierMode::Ignore);
}

#[test]
fn an_unknown_query_parameter_is_ignored() {
    let opts: GetTenantOptions = serde_html_form::from_str("fresh=true").unwrap();
    assert_eq!(opts, GetTenantOptions::new());
    let opts: GetRootTenantOptions = serde_html_form::from_str("fresh=true").unwrap();
    assert_eq!(opts, GetRootTenantOptions::new());
    let opts: GetDescendantsOptions = serde_html_form::from_str("limit=3&something_new=1").unwrap();
    assert_eq!(opts.limit(), 3);
}

/// A newer peer may send fields this version does not know: a request body to
/// an older resolver, a response to an older client.
#[test]
fn an_unknown_json_field_is_ignored() {
    let req: GetTenantsRequest = serde_json::from_value(json!({
        "ids": [ROOT],
        "status": ["active"],
        "something_new": {"nested": true},
    }))
    .unwrap();
    assert_eq!(
        req,
        GetTenantsRequest::new([tid(ROOT)]).with_status([TenantStatus::Active])
    );

    let page: GetDescendantsPage = serde_json::from_value(json!({
        "tenant": {"id": ROOT, "status": "active", "self_managed": false, "something_new": 1},
        "items": [{"id": CHILD, "status": "deleted", "parent_id": ROOT, "self_managed": false}],
        "page_info": {"limit": 2, "prev_cursor": null, "something_new": 1},
        "something_new": "x",
    }))
    .unwrap();
    assert_eq!(
        page,
        GetDescendantsPage::new(
            TenantRef::new(tid(ROOT), TenantStatus::Active),
            vec![TenantRef::new(tid(CHILD), TenantStatus::Deleted).with_parent_id(tid(ROOT))],
            None,
            2,
        )
    );
}

#[test]
fn an_unknown_query_value_is_refused() {
    assert!(serde_html_form::from_str::<GetDescendantsOptions>("status=provisioning").is_err());
    assert!(serde_html_form::from_str::<GetAncestorsOptions>("barrier_mode=Ignore").is_err());
}

#[test]
fn defaulted_query_fields_are_optional_in_openapi() {
    let specs = GetDescendantsOptions::openapi_params();
    let names: Vec<&str> = specs.iter().map(|s| s.name).collect();
    assert_eq!(
        names,
        ["status", "barrier_mode", "max_depth", "limit", "cursor"]
    );
    for spec in specs {
        assert!(!spec.required, "{} is optional", spec.name);
    }
    assert!(specs.iter().any(|s| s.name == "status" && s.array));
    for spec in GetAncestorsOptions::openapi_params() {
        assert!(!spec.required, "{} is optional", spec.name);
    }
    assert!(GetTenantOptions::openapi_params().is_empty());
    assert!(GetRootTenantOptions::openapi_params().is_empty());
}

#[test]
fn matches_status_with_an_empty_filter_matches_all() {
    let tenant = TenantRef::new(tid(ROOT), TenantStatus::Deleted);
    assert!(matches_status(&tenant, &[]));
    assert!(matches_status(&tenant, &[TenantStatus::Deleted]));
    assert!(!matches_status(&tenant, &[TenantStatus::Active]));
}
