use account_management_sdk::MembershipSelector;
use toolkit_odata::parse_filter_string;
use uuid::Uuid;

use super::parse_selector;
use crate::domain::error::DomainError;

const GROUP: Uuid = Uuid::from_u128(0x1);
const USER: Uuid = Uuid::from_u128(0x2);

fn parse(filter: Option<&str>) -> Result<MembershipSelector, DomainError> {
    let filter = filter.map(|text| parse_filter_string(text).expect("OData").into_expr());
    parse_selector(filter.as_ref())
}

#[test]
fn users_or_one_group_can_be_selected() {
    let users = parse(Some(&format!("user_id in ({USER}, {GROUP})")));
    let group = parse(Some(&format!("group_id eq {GROUP}")));

    assert_eq!(
        users.expect("users"),
        MembershipSelector::Users(vec![USER, GROUP])
    );
    assert_eq!(group.expect("a group"), MembershipSelector::Group(GROUP));
}

/// The client learns which part of its filter is wrong, beside the two forms that
/// are right.
#[test]
fn a_refusal_names_the_part_that_is_wrong() {
    for (filter, why) in [
        (
            Some("name eq 'Admins'".to_owned()),
            Some("Unknown field: name"),
        ),
        (
            Some("group_id eq 'Admins'".to_owned()),
            Some("Type mismatch for field group_id"),
        ),
        (
            Some(format!("group_id ne {GROUP}")),
            Some("`ne` on field `group_id`"),
        ),
        // Every part is right, but it is none of the two forms.
        (
            Some(format!("group_id eq {GROUP} or group_id eq {USER}")),
            None,
        ),
        (None, None),
    ] {
        let refused = parse(filter.as_deref());
        let Err(DomainError::Validation { detail }) = refused else {
            panic!("{filter:?}: {refused:?}");
        };
        assert!(detail.contains("`user_id in (...)`"), "{detail}");
        assert!(detail.contains("`group_id eq ...`"), "{detail}");
        match why {
            Some(why) => assert!(detail.contains(why), "{detail}"),
            None => assert!(detail.ends_with("with one group id"), "{detail}"),
        }
    }
}
