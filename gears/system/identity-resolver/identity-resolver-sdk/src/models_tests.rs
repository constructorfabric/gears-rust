use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::*;
use crate::ids::UserId;

const TENANT: Uuid = Uuid::from_u128(0x7e4a);
const ID: Uuid = Uuid::from_u128(0x000a_11ce);

const STATES: [(UserGroupState, &str); 3] = [
    (UserGroupState::Absent, "absent"),
    (UserGroupState::Active, "active"),
    (UserGroupState::Deleting, "deleting"),
];

fn groups(count: u128) -> Vec<UserGroupId> {
    (1..=count)
        .map(|n| UserGroupId(Uuid::from_u128(n)))
        .collect()
}

fn direct(tenant: Uuid, user: Uuid) -> GetDirectGroupIdsRequest {
    GetDirectGroupIdsRequest::new(UserRef::new(TenantId(tenant), UserId(user)))
}

fn group_state(tenant: Uuid, group: Uuid) -> GetGroupStateRequest {
    GetGroupStateRequest::new(TenantId(tenant), UserGroupId(group))
}

/// `value` is `json` on the wire, in both directions.
#[track_caller]
fn golden<T>(value: &T, json: Value)
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    assert_eq!(serde_json::to_value(value).unwrap(), json);
    assert_eq!(&serde_json::from_value::<T>(json).unwrap(), value);
}

#[test]
fn the_wire_form_of_every_model() {
    golden(
        &direct(TENANT, ID),
        json!({ "user": { "tenant_id": TENANT, "user_id": ID } }),
    );
    golden(
        &GetDirectGroupIdsResponse::new(vec![UserGroupId(ID), UserGroupId(TENANT)]),
        json!({ "group_ids": [ID, TENANT] }),
    );
    golden(
        &GetDirectGroupIdsResponse::new(Vec::new()),
        json!({ "group_ids": [] }),
    );
    golden(
        &group_state(TENANT, ID),
        json!({ "tenant_id": TENANT, "group_id": ID }),
    );
    for (state, text) in STATES {
        golden(
            &GetGroupStateResponse::new(state, false),
            json!({ "state": text, "role_assignable": false }),
        );
    }
    golden(
        &GetGroupStateResponse::new(UserGroupState::Deleting, true),
        json!({ "state": "deleting", "role_assignable": true }),
    );
}

/// A newer resolver can add a field to a response. It does not change what the
/// fields mean that this version knows.
#[test]
fn an_unknown_field_of_a_response_is_ignored() {
    let groups: GetDirectGroupIdsResponse =
        serde_json::from_value(json!({ "group_ids": [ID], "later": 1 })).unwrap();
    assert_eq!(groups.group_ids, [UserGroupId(ID)]);
    let answer: GetGroupStateResponse =
        serde_json::from_value(json!({ "state": "active", "role_assignable": true, "later": 1 }))
            .unwrap();
    assert_eq!(answer.state, UserGroupState::Active);
    assert!(answer.role_assignable);
}

/// A newer resolver can have a state that this version does not know. It is no answer,
/// and above all not one of the states that this version knows.
#[test]
fn an_unknown_state_is_no_answer() {
    for state in [
        json!("archived"),
        json!("Active"),
        json!(""),
        json!(null),
        json!(1),
        // `serde` reads a value of an enum also from an object with its name.
        json!({ "absent": null }),
        json!({ "active": null }),
        json!(["absent"]),
    ] {
        let answer = json!({ "state": state, "role_assignable": false });
        assert!(serde_json::from_value::<GetGroupStateResponse>(answer).is_err());
        assert!(serde_json::from_value::<UserGroupState>(state).is_err());
    }
}

/// A group that is not there has no properties.
#[test]
fn an_absent_group_that_is_role_assignable_is_refused() {
    for (state, _) in STATES {
        for role_assignable in [false, true] {
            let expected = if state == UserGroupState::Absent && role_assignable {
                Err(InvalidGroupState::AbsentAndRoleAssignable)
            } else {
                Ok(())
            };
            let answer = GetGroupStateResponse::new(state, role_assignable);
            assert_eq!(answer.check(), expected, "{answer:?}");
        }
    }
    assert_eq!(
        InvalidGroupState::AbsentAndRoleAssignable.as_str(),
        "absent_and_role_assignable"
    );
}

/// `json` is a valid `T`, and it is not one with a field more in the object at
/// `at`.
#[track_caller]
fn refuses_a_new_input<T: DeserializeOwned + std::fmt::Debug>(json: &Value, at: &str) {
    serde_json::from_value::<T>(json.clone()).expect("valid without the field");
    let mut newer = json.clone();
    let object = newer.pointer_mut(at).and_then(Value::as_object_mut);
    object
        .expect("an object")
        .insert("later".to_owned(), json!(1));
    let err = serde_json::from_value::<T>(newer).expect_err("a new input");
    assert!(err.to_string().contains("unknown field `later`"), "{err}");
}

/// A newer consumer can ask for something that this version does not know. An
/// answer to another question would be wrong, so there is none.
#[test]
fn an_unknown_field_of_a_request_is_refused() {
    let direct = json!({ "user": { "tenant_id": TENANT, "user_id": ID } });
    refuses_a_new_input::<GetDirectGroupIdsRequest>(&direct, "");
    refuses_a_new_input::<GetDirectGroupIdsRequest>(&direct, "/user");
    refuses_a_new_input::<UserRef>(&direct["user"], "");
    let group = json!({ "tenant_id": TENANT, "group_id": ID });
    refuses_a_new_input::<GetGroupStateRequest>(&group, "");
}

/// `serde` reads a struct also from an array with its values in order. Then
/// `[[]]` would be "no groups" and `["absent",false]` "no such group".
#[test]
fn an_array_is_no_model() {
    let user = json!([TENANT, ID]);
    assert!(serde_json::from_value::<GetDirectGroupIdsResponse>(json!([[]])).is_err());
    assert!(serde_json::from_value::<GetGroupStateResponse>(json!(["absent", false])).is_err());
    assert!(serde_json::from_value::<GetGroupStateRequest>(user.clone()).is_err());
    assert!(serde_json::from_value::<UserRef>(user.clone()).is_err());
    for request in [json!([user]), json!({ "user": user })] {
        assert!(serde_json::from_value::<GetDirectGroupIdsRequest>(request).is_err());
    }
}

/// Whatever is no answer must not be read as "no groups" or as "no such group".
#[test]
fn an_answer_without_its_field_is_no_answer() {
    for json in [json!({}), json!(null), json!({ "group_ids": null })] {
        assert!(serde_json::from_value::<GetDirectGroupIdsResponse>(json).is_err());
    }
    for json in [
        json!({}),
        json!(null),
        json!({ "state": "absent" }),
        json!({ "role_assignable": false }),
        json!({ "state": null, "role_assignable": null }),
    ] {
        assert!(serde_json::from_value::<GetGroupStateResponse>(json).is_err());
    }
}

/// The smallest body limit that a resolver may have comes from this constant.
#[test]
fn the_largest_request_has_the_documented_size() {
    let sizes = [
        serde_json::to_vec(&direct(TENANT, ID)).unwrap().len(),
        serde_json::to_vec(&group_state(TENANT, ID)).unwrap().len(),
    ];
    assert_eq!(sizes.into_iter().max(), Some(MAX_REQUEST_BODY_BYTES));
}

/// A request can get into a log line, and the id of a user must not.
#[test]
fn the_debug_form_of_a_request_hides_the_user() {
    let text = format!("{:?}", direct(TENANT, ID));
    assert!(text.contains(&TENANT.to_string()), "{text}");
    assert!(!text.contains(&ID.to_string()), "{text}");
}

#[test]
fn a_set_of_unique_ids_up_to_the_maximum_is_an_answer() {
    assert_eq!(MAX_DIRECT_GROUPS, 10_000);
    for count in [0, 1, MAX_DIRECT_GROUPS as u128] {
        assert_eq!(
            GetDirectGroupIdsResponse::new(groups(count)).check(),
            Ok(())
        );
    }
}

#[test]
fn one_id_more_than_the_maximum_is_refused() {
    let response = GetDirectGroupIdsResponse::new(groups(MAX_DIRECT_GROUPS as u128 + 1));
    assert_eq!(response.check(), Err(InvalidGroupSet::TooManyGroups));
}

/// A nil id names no group. The rest of such an answer is no better.
#[test]
fn a_nil_group_is_refused() {
    let nil = UserGroupId(Uuid::nil());
    for ids in [vec![nil], vec![groups(1)[0], nil], vec![nil, nil]] {
        assert_eq!(
            GetDirectGroupIdsResponse::new(ids).check(),
            Err(InvalidGroupSet::NilGroup)
        );
    }
}

/// The codes go into log lines and must stay as they are.
#[test]
fn every_wrong_set_has_a_code_of_its_own() {
    assert_eq!(InvalidGroupSet::TooManyGroups.as_str(), "too_many_groups");
    assert_eq!(InvalidGroupSet::NilGroup.as_str(), "nil_group");
    assert_eq!(InvalidGroupSet::RepeatedGroup.as_str(), "repeated_group");
}

#[test]
fn a_repeated_id_is_refused() {
    let mut ids = groups(3);
    ids.push(ids[0]);
    assert_eq!(
        GetDirectGroupIdsResponse::new(ids).check(),
        Err(InvalidGroupSet::RepeatedGroup)
    );
}

#[test]
fn a_request_with_both_ids_is_valid() {
    direct(TENANT, ID).validate().expect("a user");
    group_state(TENANT, ID).validate().expect("a group");
}

#[test]
fn a_nil_id_is_refused_by_the_name_of_its_field() {
    for (result, field) in [
        (direct(Uuid::nil(), ID).validate(), "user.tenant_id"),
        (direct(TENANT, Uuid::nil()).validate(), "user.user_id"),
        (group_state(Uuid::nil(), ID).validate(), "tenant_id"),
        (group_state(TENANT, Uuid::nil()).validate(), "group_id"),
    ] {
        let err = result.expect_err(field);
        assert!(matches!(err, CanonicalError::InvalidArgument { .. }));
        let text = format!("{err:?}");
        assert!(text.contains(&format!("\"{field}\"")), "{text}");
        assert!(text.contains("NIL_ID"), "{text}");
    }
}

/// Two types with one name and different schemas stop the start-up of a host, and an
/// API gateway has the schemas of all its gears in one document.
#[test]
fn every_schema_has_the_prefix_of_the_gear() {
    use utoipa::ToSchema as _;
    let names = [
        UserId::name(),
        UserGroupId::name(),
        UserRef::name(),
        GetDirectGroupIdsRequest::name(),
        GetDirectGroupIdsResponse::name(),
        GetGroupStateRequest::name(),
        GetGroupStateResponse::name(),
        UserGroupState::name(),
    ];
    assert_eq!(
        names,
        [
            "IdentityResolverUserId",
            "IdentityResolverUserGroupId",
            "IdentityResolverUserRef",
            "IdentityResolverGetDirectGroupIdsRequest",
            "IdentityResolverGetDirectGroupIdsResponse",
            "IdentityResolverGetGroupStateRequest",
            "IdentityResolverGetGroupStateResponse",
            "IdentityResolverUserGroupState",
        ]
    );
}
