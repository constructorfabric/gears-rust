use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::*;

const TENANT: TenantId = TenantId(Uuid::from_u128(0x7e4a));
const OTHER: TenantId = TenantId(Uuid::from_u128(0x7e4b));
const ID: Uuid = Uuid::from_u128(0x000a_11ce);
const SECOND: Uuid = Uuid::from_u128(0x000b_0b00);
const NAMES: [&str; 5] = ["ann.lee", "Ann", "Lee", "Ann Lee", "ann@example.com"];

fn ids(count: usize) -> Vec<Uuid> {
    (1..).take(count).map(Uuid::from_u128).collect()
}

fn users_of(ids: &[Uuid]) -> GetUsersRequest {
    GetUsersRequest::new(TENANT, ids.iter().copied().map(UserId))
}

fn groups_of(ids: &[Uuid]) -> GetGroupsRequest {
    GetGroupsRequest::new(TENANT, ids.iter().copied().map(UserGroupId))
}

fn ann() -> UserInfo {
    UserInfo::new(UserId(ID), TENANT)
        .with_username(NAMES[0])
        .with_first_name(NAMES[1])
        .with_last_name(NAMES[2])
        .with_display_name(NAMES[3])
        .with_email(NAMES[4])
}

/// `value` is `json` on the wire, in both directions.
#[track_caller]
fn golden<T>(value: &T, json: Value)
where
    T: Serialize + DeserializeOwned + PartialEq + fmt::Debug,
{
    assert_eq!(serde_json::to_value(value).unwrap(), json);
    assert_eq!(&serde_json::from_value::<T>(json).unwrap(), value);
}

#[test]
fn the_wire_form_of_every_model() {
    golden(
        &users_of(&[ID, SECOND]),
        json!({ "tenant_id": TENANT, "user_ids": [ID, SECOND] }),
    );
    golden(
        &groups_of(&[ID]),
        json!({ "tenant_id": TENANT, "group_ids": [ID] }),
    );
    golden(
        &IsUserInTenantRequest::new(UserRef::new(TENANT, UserId(ID))),
        json!({ "user": { "tenant_id": TENANT, "user_id": ID } }),
    );
    golden(
        &GetUsersResponse::new(vec![ann(), UserInfo::new(UserId(SECOND), TENANT)]),
        json!({ "users": [
            {
                "id": ID,
                "tenant_id": TENANT,
                "username": "ann.lee",
                "first_name": "Ann",
                "last_name": "Lee",
                "display_name": "Ann Lee",
                "email": "ann@example.com",
            },
            { "id": SECOND, "tenant_id": TENANT },
        ] }),
    );
    golden(&GetUsersResponse::new(Vec::new()), json!({ "users": [] }));
    golden(
        &GetGroupsResponse::new(vec![GroupInfo::new(UserGroupId(ID), TENANT, "Staff")]),
        json!({ "groups": [{ "id": ID, "tenant_id": TENANT, "name": "Staff" }] }),
    );
    golden(&GetGroupsResponse::new(Vec::new()), json!({ "groups": [] }));
    for in_tenant in [true, false] {
        golden(
            &IsUserInTenantResponse::new(in_tenant),
            json!({ "in_tenant": in_tenant }),
        );
    }
}

/// A newer resolver can add a field to a response, and a `null` name is no name.
#[test]
fn an_unknown_field_of_a_response_is_ignored() {
    let users = json!({
        "users": [{ "id": ID, "tenant_id": TENANT, "email": null, "later": 1 }],
        "later": 1,
    });
    let users: GetUsersResponse = serde_json::from_value(users).unwrap();
    assert_eq!(users.users, [UserInfo::new(UserId(ID), TENANT)]);
    let groups = json!({
        "groups": [{ "id": ID, "tenant_id": TENANT, "name": "Staff", "later": 1 }],
        "later": 1,
    });
    let groups: GetGroupsResponse = serde_json::from_value(groups).unwrap();
    assert_eq!(groups.groups.len(), 1);
    let answer = json!({ "in_tenant": true, "later": 1 });
    let answer: IsUserInTenantResponse = serde_json::from_value(answer).unwrap();
    assert!(answer.in_tenant);
}

/// `json` is a valid `T`, and it is not one with a field more in the object at `at`.
#[track_caller]
fn refuses_a_new_input<T: DeserializeOwned + fmt::Debug>(json: &Value, at: &str) {
    serde_json::from_value::<T>(json.clone()).expect("valid without the field");
    let mut newer = json.clone();
    let object = newer.pointer_mut(at).and_then(Value::as_object_mut);
    let object = object.expect("an object");
    object.insert("later".to_owned(), json!(1));
    let err = serde_json::from_value::<T>(newer).expect_err("a new input");
    assert!(err.to_string().contains("unknown field `later`"), "{err}");
}

#[test]
fn an_unknown_field_of_a_request_is_refused() {
    let users = json!({ "tenant_id": TENANT, "user_ids": [ID] });
    refuses_a_new_input::<GetUsersRequest>(&users, "");
    let groups = json!({ "tenant_id": TENANT, "group_ids": [ID] });
    refuses_a_new_input::<GetGroupsRequest>(&groups, "");
    let user = json!({ "user": { "tenant_id": TENANT, "user_id": ID } });
    refuses_a_new_input::<IsUserInTenantRequest>(&user, "");
    refuses_a_new_input::<IsUserInTenantRequest>(&user, "/user");
}

/// `serde` reads a struct also from an array with its values in order.
#[test]
fn an_array_is_no_model() {
    assert!(serde_json::from_value::<GetUsersRequest>(json!([TENANT, [ID]])).is_err());
    assert!(serde_json::from_value::<GetGroupsRequest>(json!([TENANT, [ID]])).is_err());
    assert!(serde_json::from_value::<IsUserInTenantRequest>(json!([[TENANT, ID]])).is_err());
    assert!(serde_json::from_value::<GetUsersResponse>(json!([[]])).is_err());
    assert!(serde_json::from_value::<GetGroupsResponse>(json!([[]])).is_err());
    assert!(serde_json::from_value::<IsUserInTenantResponse>(json!([false])).is_err());
    assert!(serde_json::from_value::<GroupInfo>(json!([ID, TENANT, "Staff"])).is_err());
    let user = json!([ID, TENANT, null, null, null, null, null]);
    assert!(serde_json::from_value::<UserInfo>(user).is_err());
}

/// Whatever is no answer must not be read as "missing or hidden", or as "not there".
#[test]
fn an_answer_without_its_field_is_no_answer() {
    for json in [json!({}), json!(null), json!({ "users": null })] {
        assert!(serde_json::from_value::<GetUsersResponse>(json).is_err());
    }
    for json in [json!({}), json!(null), json!({ "groups": null })] {
        assert!(serde_json::from_value::<GetGroupsResponse>(json).is_err());
    }
    for json in [json!({}), json!(null), json!({ "in_tenant": null })] {
        assert!(serde_json::from_value::<IsUserInTenantResponse>(json).is_err());
    }
    for record in [json!({ "id": ID }), json!({ "tenant_id": TENANT })] {
        assert!(serde_json::from_value::<UserInfo>(record.clone()).is_err());
        assert!(serde_json::from_value::<GroupInfo>(record).is_err());
    }
}

/// The smallest body limit of a resolver with the directory comes from this constant.
#[test]
fn the_largest_request_has_the_documented_size() {
    let all = ids(MAX_LOOKUP_IDS);
    let sizes = [
        serde_json::to_vec(&users_of(&all)).unwrap().len(),
        serde_json::to_vec(&groups_of(&all)).unwrap().len(),
        serde_json::to_vec(&IsUserInTenantRequest::new(UserRef::new(
            TENANT,
            UserId(ID),
        )))
        .unwrap()
        .len(),
    ];
    assert_eq!(
        sizes.into_iter().max(),
        Some(MAX_DIRECTORY_REQUEST_BODY_BYTES)
    );
}

#[test]
fn no_debug_form_shows_a_name_or_a_user() {
    let users = GetUsersResponse::new(vec![ann()]);
    let staff = GroupInfo::new(UserGroupId(SECOND), TENANT, "Staff");
    let texts = [
        format!("{:?} {:#?}", ann(), ann()),
        format!("{users:?}"),
        format!("{:?}", users_of(&[ID])),
        format!(
            "{:?}",
            IsUserInTenantRequest::new(UserRef::new(TENANT, UserId(ID)))
        ),
    ];
    for text in texts {
        for hidden in NAMES.into_iter().chain([ID.to_string().as_str()]) {
            assert!(!text.contains(hidden), "{text}");
        }
        assert!(text.contains(&TENANT.to_string()), "{text}");
    }
    let text = format!(
        "{staff:?} {:?}",
        GetGroupsResponse::new(vec![staff.clone()])
    );
    assert!(!text.contains("Staff"), "{text}");
    assert!(text.contains(&SECOND.to_string()), "{text}");
}

#[test]
fn one_to_the_maximum_of_different_ids_is_a_request() {
    assert_eq!(MAX_LOOKUP_IDS, 100);
    for count in [1, MAX_LOOKUP_IDS] {
        users_of(&ids(count)).validate().expect("users");
        groups_of(&ids(count)).validate().expect("groups");
    }
    let user = UserRef::new(TENANT, UserId(ID));
    IsUserInTenantRequest::new(user).validate().expect("a user");
}

/// Repeated ids do not count, in whatever order they come.
#[test]
fn repeated_ids_count_once() {
    let mut repeated = ids(MAX_LOOKUP_IDS);
    repeated.extend(ids(MAX_LOOKUP_IDS));
    users_of(&repeated).validate().expect("users");
    groups_of(&repeated).validate().expect("groups");

    let once = users_of(&[SECOND, ID, SECOND, ID]).without_repeats();
    assert_eq!(once, users_of(&[SECOND, ID]));
    let once = groups_of(&[ID, ID, SECOND]).without_repeats();
    assert_eq!(once, groups_of(&[ID, SECOND]));
}

#[test]
fn a_wrong_request_is_refused_by_the_name_of_its_field() {
    let (nil, too_many) = (Uuid::nil(), ids(MAX_LOOKUP_IDS + 1));
    let no_tenant = TenantId(nil);
    let in_tenant = |tenant, user| IsUserInTenantRequest::new(UserRef::new(tenant, UserId(user)));
    for (result, field, reason) in [
        (users_of(&[]).validate(), "user_ids", "NO_IDS"),
        (groups_of(&[]).validate(), "group_ids", "NO_IDS"),
        (users_of(&too_many).validate(), "user_ids", "TOO_MANY_IDS"),
        (groups_of(&too_many).validate(), "group_ids", "TOO_MANY_IDS"),
        (users_of(&[ID, nil]).validate(), "user_ids", "NIL_ID"),
        (groups_of(&[ID, nil]).validate(), "group_ids", "NIL_ID"),
        (
            GetUsersRequest::new(no_tenant, [UserId(ID)]).validate(),
            "tenant_id",
            "NIL_ID",
        ),
        (
            GetGroupsRequest::new(no_tenant, [UserGroupId(ID)]).validate(),
            "tenant_id",
            "NIL_ID",
        ),
        (
            in_tenant(no_tenant, ID).validate(),
            "user.tenant_id",
            "NIL_ID",
        ),
        (in_tenant(TENANT, nil).validate(), "user.user_id", "NIL_ID"),
    ] {
        let err = result.expect_err(field);
        assert!(matches!(err, CanonicalError::InvalidArgument { .. }));
        let text = format!("{err:?}");
        assert!(text.contains(&format!("\"{field}\"")), "{text}");
        assert!(text.contains(reason), "{text}");
        assert!(!text.contains(&ID.to_string()), "{text}");
    }
}

#[test]
fn the_records_of_an_answer_are_checked() {
    let user = |id, tenant| UserInfo::new(UserId(id), tenant);
    let group = |id, tenant| GroupInfo::new(UserGroupId(id), tenant, "Staff");
    let third = Uuid::from_u128(3);
    for (records, expected) in [
        (vec![], Ok(())),
        (vec![(SECOND, TENANT)], Ok(())),
        (vec![(SECOND, TENANT), (ID, TENANT)], Ok(())),
        (vec![(ID, OTHER)], Err(InvalidRecord::OfAnotherTenant)),
        (
            vec![(ID, TENANT), (SECOND, OTHER)],
            Err(InvalidRecord::OfAnotherTenant),
        ),
        (vec![(third, TENANT)], Err(InvalidRecord::NotAskedFor)),
        // Nobody can ask for a nil id, or for something in a nil tenant.
        (
            vec![(ID, TENANT), (Uuid::nil(), TENANT)],
            Err(InvalidRecord::NotAskedFor),
        ),
        (
            vec![(ID, TenantId(Uuid::nil()))],
            Err(InvalidRecord::OfAnotherTenant),
        ),
        (
            vec![(ID, TENANT), (SECOND, TENANT), (ID, TENANT)],
            Err(InvalidRecord::Repeated),
        ),
    ] {
        let users = records.iter().map(|(id, tenant)| user(*id, *tenant));
        let users = GetUsersResponse::new(users.collect());
        assert_eq!(users.check(&users_of(&[ID, SECOND])), expected);
        let groups = records.iter().map(|(id, tenant)| group(*id, *tenant));
        let groups = GetGroupsResponse::new(groups.collect());
        assert_eq!(groups.check(&groups_of(&[ID, SECOND])), expected);
    }
}

/// The codes go into log lines and must stay as they are.
#[test]
fn every_wrong_record_has_a_code_of_its_own() {
    assert_eq!(InvalidRecord::NotAskedFor.as_str(), "record_not_asked_for");
    assert_eq!(
        InvalidRecord::OfAnotherTenant.as_str(),
        "record_of_another_tenant"
    );
    assert_eq!(InvalidRecord::Repeated.as_str(), "repeated_record");
}

#[test]
fn every_schema_has_the_prefix_of_the_gear() {
    use utoipa::ToSchema as _;
    let names = [
        GetUsersRequest::name(),
        GetGroupsRequest::name(),
        IsUserInTenantRequest::name(),
        UserInfo::name(),
        GroupInfo::name(),
        GetUsersResponse::name(),
        GetGroupsResponse::name(),
        IsUserInTenantResponse::name(),
    ];
    assert_eq!(
        names,
        [
            "IdentityResolverGetUsersRequest",
            "IdentityResolverGetGroupsRequest",
            "IdentityResolverIsUserInTenantRequest",
            "IdentityResolverUserInfo",
            "IdentityResolverGroupInfo",
            "IdentityResolverGetUsersResponse",
            "IdentityResolverGetGroupsResponse",
            "IdentityResolverIsUserInTenantResponse",
        ]
    );
}
