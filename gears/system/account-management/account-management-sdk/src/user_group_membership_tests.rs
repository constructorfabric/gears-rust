use serde_json::json;
use uuid::Uuid;

use super::{UserGroupMember, UserGroupMembership};

const USER: Uuid = Uuid::from_u128(1);
const GROUP: Uuid = Uuid::from_u128(2);

/// A name that the caller does not get is absent and not `null`.
#[test]
fn a_name_is_absent_unless_it_is_known() {
    let hidden = UserGroupMember::new(USER);
    assert_eq!(
        serde_json::to_value(&hidden).expect("JSON"),
        json!({ "user_id": USER })
    );
    let hidden = UserGroupMembership::new(USER, GROUP);
    assert_eq!(
        serde_json::to_value(&hidden).expect("JSON"),
        json!({ "user_id": USER, "group_id": GROUP })
    );
}

#[test]
fn each_name_has_its_own_field() {
    let member = UserGroupMember::new(USER)
        .with_display_name("Ada L")
        .with_username("ada");
    let json = json!({ "user_id": USER, "display_name": "Ada L", "username": "ada" });
    assert_eq!(serde_json::to_value(&member).expect("JSON"), json);
    assert_eq!(
        serde_json::from_value::<UserGroupMember>(json).expect("a member"),
        member
    );

    let link = UserGroupMembership::new(USER, GROUP)
        .with_group_name("Admins")
        .with_user_display_name("Ada L");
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
