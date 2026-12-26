use std::time::Duration;

use account_management_sdk::IdpUser;
use identity_resolver::config::DEFAULT_PLUGIN_TIMEOUT_MS;
use identity_resolver_sdk::{TenantId, UserId, UserInfo};
use uuid::Uuid;

use super::user_info;
use crate::config::UserGroupsConfig;
use crate::domain::directory::service::TIME_LIMIT;

const TENANT: TenantId = TenantId(Uuid::from_u128(0xA));
const USER: Uuid = Uuid::from_u128(0xB);

/// Each name comes from its own field. None of them stands in for a missing one.
#[test]
fn a_name_is_the_one_that_the_provider_has_and_no_other() {
    let nobody = || IdpUser::new(USER, "");
    let nameless = || UserInfo::new(UserId(USER), TENANT);
    for (record, expected) in [
        (nobody(), nameless()),
        (IdpUser::new(USER, "ann"), nameless().with_username("ann")),
        (
            nobody().with_first_name("Ann"),
            nameless().with_first_name("Ann"),
        ),
        (
            nobody().with_last_name("Lee"),
            nameless().with_last_name("Lee"),
        ),
        (
            nobody().with_display_name("Ann Lee"),
            nameless().with_display_name("Ann Lee"),
        ),
        (
            nobody().with_email("ann@example.com"),
            nameless().with_email("ann@example.com"),
        ),
    ] {
        assert!(user_info(TENANT, record) == expected, "{expected:?}");
    }
}

/// Some providers store an empty text for a name that was removed.
#[test]
fn an_empty_name_is_no_name() {
    let record = IdpUser::new(USER, "")
        .with_first_name("")
        .with_last_name("")
        .with_display_name("")
        .with_email("");

    assert_eq!(
        user_info(TENANT, record),
        UserInfo::new(UserId(USER), TENANT)
    );
}

/// Otherwise the resolver gives up first, and the log of AM does not say why there is
/// no answer. It holds for the defaults. Nobody checks what an operator sets.
#[test]
fn am_ends_a_question_before_the_resolver_gives_up() {
    let resolver = Duration::from_millis(DEFAULT_PLUGIN_TIMEOUT_MS);
    let complete_facts = Duration::from_millis(UserGroupsConfig::default().read_timeout_ms);

    assert!(TIME_LIMIT < resolver);
    assert!(complete_facts < resolver);
}
