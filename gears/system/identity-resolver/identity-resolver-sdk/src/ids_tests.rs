use std::collections::{BTreeSet, HashSet};
use std::marker::PhantomData;

use serde_json::json;
use uuid::Uuid;

use super::{TenantId, UserGroupId, UserId, UserRef};

const ID: Uuid = Uuid::from_u128(0x000a_11ce);
const TENANT: Uuid = Uuid::from_u128(0x7e4a);

/// Tells whether a `T` can be made from an `F`: the constant of the type itself
/// wins over the one of the trait, and it exists only for such a pair.
struct Conversion<F, T>(PhantomData<(F, T)>);

trait Otherwise {
    const EXISTS: bool = false;
}

impl<F, T> Otherwise for Conversion<F, T> {}

impl<F, T: From<F>> Conversion<F, T> {
    const EXISTS: bool = true;
}

#[test]
fn no_id_converts_into_another() {
    const {
        assert!(Conversion::<UserId, UserId>::EXISTS, "it finds one");
        assert!(!Conversion::<UserId, UserGroupId>::EXISTS);
        assert!(!Conversion::<UserGroupId, UserId>::EXISTS);
        assert!(!Conversion::<UserId, TenantId>::EXISTS);
        assert!(!Conversion::<TenantId, UserId>::EXISTS);
        assert!(!Conversion::<UserGroupId, TenantId>::EXISTS);
        assert!(!Conversion::<TenantId, UserGroupId>::EXISTS);
    }
}

#[test]
fn an_id_is_a_plain_uuid_in_json() {
    let json = json!(ID);
    assert_eq!(serde_json::to_value(UserId(ID)).unwrap(), json);
    assert_eq!(serde_json::to_value(UserGroupId(ID)).unwrap(), json);
    let user: UserId = serde_json::from_value(json.clone()).unwrap();
    let group: UserGroupId = serde_json::from_value(json).unwrap();
    assert_eq!((user, group), (UserId(ID), UserGroupId(ID)));
}

#[test]
fn a_reference_is_an_object_with_both_ids_in_json() {
    let user = UserRef::new(TenantId(TENANT), UserId(ID));
    let json = json!({ "tenant_id": TENANT, "user_id": ID });
    assert_eq!(serde_json::to_value(user).unwrap(), json);
    assert_eq!(serde_json::from_value::<UserRef>(json).unwrap(), user);
}

#[test]
fn ids_have_the_order_of_their_uuids_and_can_be_keys() {
    let ids = [3, 1, 2, 1].map(Uuid::from_u128);
    let sorted = [1, 2, 3].map(Uuid::from_u128);
    let groups: BTreeSet<_> = ids.map(UserGroupId).into();
    let users: BTreeSet<_> = ids.map(UserId).into();
    assert!(groups.into_iter().eq(sorted.map(UserGroupId)));
    assert!(users.into_iter().eq(sorted.map(UserId)));
    assert_eq!(HashSet::from(ids.map(UserGroupId)).len(), 3);
    assert_eq!(HashSet::from(ids.map(UserId)).len(), 3);
}

/// Ids end up in log lines, and the id of a user must not.
#[test]
fn the_debug_form_hides_a_user_and_nobody_else() {
    let user = UserRef::new(TenantId(TENANT), UserId(ID));
    for text in [format!("{user:?}"), format!("{user:#?}")] {
        assert!(text.contains(&TENANT.to_string()), "{text}");
        assert_hidden(&text);
    }
    for text in [format!("{:?}", UserId(ID)), format!("{:#?}", UserId(ID))] {
        assert!(text.contains("UserId"), "{text}");
        assert_hidden(&text);
    }
    let group = format!("{:?}", UserGroupId(ID));
    assert!(group.contains(&ID.to_string()), "{group}");
}

#[track_caller]
fn assert_hidden(text: &str) {
    assert!(!text.contains(&ID.to_string()), "{text}");
    assert!(!text.contains(&ID.simple().to_string()), "{text}");
}

/// The same user id in another tenant is another user.
#[test]
fn a_reference_is_a_user_in_a_tenant() {
    let user = |tenant| UserRef::new(TenantId(tenant), UserId(ID));
    assert_eq!(user(TENANT), user(TENANT));
    assert_ne!(user(TENANT), user(Uuid::nil()));
}
