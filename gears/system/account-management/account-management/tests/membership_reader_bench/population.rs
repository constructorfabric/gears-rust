use std::collections::HashSet;

use crate::membership_reader::population::{AM_PROFILE, SIZES};

/// The numbers of the deployment profile in the requirements.
#[test]
fn the_profile_has_the_size_of_the_deployment() {
    let ids = |all: Vec<uuid::Uuid>| all.into_iter().collect::<HashSet<_>>().len();
    assert_eq!(AM_PROFILE.tenants, 100_000);
    let groups = AM_PROFILE.groups().map(|(_, _, id)| id);
    assert_eq!(ids(groups.collect()), 30_000);
    let users = AM_PROFILE.users().map(|(_, _, id)| id);
    assert_eq!(ids(users.collect()), 300_000);
}

#[test]
fn every_size_has_as_many_test_users_with_groups_of_their_own() {
    let users = AM_PROFILE.test_users();
    for size in SIZES {
        let of_size: Vec<_> = users.iter().filter(|u| u.groups.len() == size).collect();
        assert_eq!(of_size.len(), 20, "{size}");
        let different: HashSet<_> = of_size.iter().map(|user| &user.groups).collect();
        assert!(different.len() == 20 || size == 0, "{size}");
        for user in of_size {
            assert!(user.groups.is_sorted_by(|a, b| a < b), "each group once");
        }
    }
    let most = AM_PROFILE.ceiling_users();
    assert!(most.iter().all(|user| user.groups.len() == 10_000));
}

/// Otherwise a read that forgets the tenant would give the right answer.
#[test]
fn every_test_user_has_links_in_another_tenant() {
    let links = AM_PROFILE.test_links();
    let different: HashSet<_> = links.iter().map(|l| (l.tenant, l.group, l.user)).collect();
    assert_eq!(different.len(), links.len(), "no link twice");
    for user in AM_PROFILE.test_users() {
        let of_user = links.iter().filter(|link| link.user == user.id);
        let foreign = of_user.filter(|link| link.tenant != user.tenant);
        assert_eq!(foreign.count(), 2);
    }
}
