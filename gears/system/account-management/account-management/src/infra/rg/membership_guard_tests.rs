//! Tests for [`super::RgUserGroupGuard`] alone. `tests/rg_membership_guard.rs`
//! has the guard in a process with Resource Group.

#![allow(clippy::expect_used)]

use account_management_sdk::USER_RESOURCE_TYPE;
use toolkit_gts::gts_id;
use uuid::Uuid;

use super::*;

const TEAM: &str = gts_id!("cf.core.rg.group.v2~cf.core.am.user_group.v1~cf.test.am.team.v1~");
const SQUAD: &str =
    gts_id!("cf.core.rg.group.v2~cf.core.am.user_group.v1~cf.test.am.team.v1~cf.test.am.squad.v1~");

async fn add(native_groups: bool, group_type: &str, resource_type: &str) -> Result<(), String> {
    let change = MembershipChange::Add {
        tenant_id: Uuid::new_v4(),
        group_id: Uuid::new_v4(),
        group_type: group_type.to_owned(),
        resource_type: resource_type.to_owned(),
        resource_id: "somebody".to_owned(),
    };
    let guard = RgUserGroupGuard::new(native_groups);
    let answer = guard.check(&SecurityContext::anonymous(), &change).await;
    answer.map_err(|err| match err {
        MembershipGuardError::Refused { reason, .. } => reason,
        other => panic!("expected a refusal, got {other:?}"),
    })
}

#[tokio::test]
async fn nobody_joins_a_user_group_of_resource_group_while_the_native_ones_are_on() {
    for group_type in [USER_GROUP_RG_TYPE_CODE, TEAM, SQUAD] {
        // Whatever the member is.
        for resource_type in [USER_RESOURCE_TYPE, gts_id!("cf.test.am.robot.v1~")] {
            let refused = add(true, group_type, resource_type).await;
            assert_eq!(
                refused,
                Err("NATIVE_USER_GROUPS_ENABLED".to_owned()),
                "{group_type} {resource_type}"
            );
            let admitted = add(false, group_type, resource_type).await;
            assert_eq!(admitted, Ok(()), "{group_type} {resource_type}");
        }
    }
}

#[tokio::test]
async fn groups_of_other_types_are_open_to_everybody() {
    for group_type in [
        gts_id!("cf.core.rg.group.v2~"),
        gts_id!("cf.core.rg.group.v2~cf.test.am.class.v1~"),
        // The names begin like the one of AM.
        gts_id!("cf.core.rg.group.v2~cf.core.am.user_group_of_a_class.v1~"),
        gts_id!("cf.core.rg.group.v2~cf.core.am.user_group.v10~"),
        // The name of AM behind another one.
        gts_id!("cf.core.rg.group.v2~cf.test.am.class.v1~cf.core.am.user_group.v1~"),
        "no type at all",
    ] {
        for native_groups in [true, false] {
            let admitted = add(native_groups, group_type, USER_RESOURCE_TYPE).await;
            assert_eq!(admitted, Ok(()), "{group_type}");
        }
    }
}
