use serde_json::json;
use uuid::Uuid;

use super::{UserGroupMember, UserGroupMembership};

const USER: Uuid = Uuid::from_u128(1);
const GROUP: Uuid = Uuid::from_u128(2);

/// A name that the caller does not get is absent and not `null`.
#[test]
fn a_name_is_absent_unless_it_is_known() {
    let hidden = UserGroupMember::new(USER, None, None);
    assert_eq!(
        serde_json::to_value(&hidden).expect("JSON"),
        json!({ "user_id": USER })
    );
    let hidden = UserGroupMembership::new(USER, GROUP, None, None);
    assert_eq!(
        serde_json::to_value(&hidden).expect("JSON"),
        json!({ "user_id": USER, "group_id": GROUP })
    );
}

#[test]
fn each_name_has_its_own_field() {
    let member = UserGroupMember::new(USER, Some("Ada L".to_owned()), Some("ada".to_owned()));
    let json = json!({ "user_id": USER, "display_name": "Ada L", "username": "ada" });
    assert_eq!(serde_json::to_value(&member).expect("JSON"), json);
    assert_eq!(
        serde_json::from_value::<UserGroupMember>(json).expect("a member"),
        member
    );

    let names = (Some("Admins".to_owned()), Some("Ada L".to_owned()));
    let link = UserGroupMembership::new(USER, GROUP, names.0, names.1);
    let json = json!({
        "user_id": USER,
        "group_id": GROUP,
        "group_name": "Admins",
        "user_display_name": "Ada L",
    });
    assert_eq!(serde_json::to_value(&link).expect("JSON"), json);
    assert_eq!(
        serde_json::from_value::<UserGroupMembership>(json).expect("a link"),
        link
    );
}
