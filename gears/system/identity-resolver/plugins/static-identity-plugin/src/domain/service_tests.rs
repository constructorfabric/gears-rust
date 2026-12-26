use std::collections::BTreeSet;
use std::sync::Arc;

use identity_resolver_sdk::testing::{
    TestDirectory, TestGroup, conformance, directory_conformance,
};
use identity_resolver_sdk::{IdentityDirectoryPluginBackend, IdentityResolverPluginBackend};

use super::*;

const fn uuid(id: u128) -> Uuid {
    Uuid::from_u128(id)
}

fn user(tenant: u128, id: u128) -> UserConfig {
    UserConfig {
        tenant_id: TenantId(uuid(tenant)),
        id: UserId(uuid(id)),
        username: None,
        first_name: None,
        last_name: None,
        display_name: None,
        email: None,
        hidden_from: HiddenFrom::Nobody,
    }
}

fn group(tenant: u128, id: u128, members: &[u128]) -> GroupConfig {
    GroupConfig {
        tenant_id: TenantId(uuid(tenant)),
        id: UserGroupId(uuid(id)),
        name: "a group".to_owned(),
        hidden_from: HiddenFrom::Nobody,
        members: members.iter().map(|id| UserId(uuid(*id))).collect(),
        state: GroupState::Active,
        role_assignable: true,
    }
}

fn verifier(tenant: u128, subject: u128) -> VerifierConfig {
    VerifierConfig {
        tenant_id: TenantId(uuid(tenant)),
        subject_id: uuid(subject),
    }
}

fn config(
    users: Vec<UserConfig>,
    groups: Vec<GroupConfig>,
    verifiers: Vec<VerifierConfig>,
) -> StaticIdentityPluginConfig {
    StaticIdentityPluginConfig {
        vendor: "acme".to_owned(),
        priority: 0,
        users,
        groups,
        verifiers,
    }
}

fn ctx(tenant: u128, subject: u128) -> SecurityContext {
    let ctx = SecurityContext::builder().subject_id(uuid(subject));
    ctx.subject_tenant_id(uuid(tenant)).build().unwrap()
}

/// The groups of the suite, with their members as the users.
fn with_groups(groups: Vec<TestGroup>) -> Service {
    let members = groups.iter().flat_map(|group| {
        let members = group.members.iter();
        members.map(|id| (group.tenant_id.0.as_u128(), id.0.as_u128()))
    });
    let members: BTreeSet<_> = members.collect();
    let users = members.into_iter().map(|(tenant, id)| user(tenant, id));
    let users = users.collect();
    let groups = groups.into_iter().map(|group| GroupConfig {
        tenant_id: group.tenant_id,
        id: group.group_id,
        name: "a group".to_owned(),
        hidden_from: HiddenFrom::Nobody,
        members: group.members,
        state: if group.deleting {
            GroupState::Deleting
        } else {
            GroupState::Active
        },
        role_assignable: group.role_assignable,
    });
    Service::from_config(config(users, groups.collect(), Vec::new())).expect("valid groups")
}

/// The users, groups and viewers of the suite.
fn with_directory(directory: TestDirectory) -> Service {
    let users = directory.users.into_iter().map(|user| UserConfig {
        tenant_id: user.info.tenant_id,
        id: user.info.id,
        username: user.info.username,
        first_name: user.info.first_name,
        last_name: user.info.last_name,
        display_name: user.info.display_name,
        email: user.info.email,
        hidden_from: HiddenFrom::Subjects(user.hidden_from),
    });
    let groups = directory.groups.into_iter().map(|group| GroupConfig {
        tenant_id: group.info.tenant_id,
        id: group.info.id,
        name: group.info.name,
        hidden_from: HiddenFrom::Subjects(group.hidden_from),
        members: Vec::new(),
        state: GroupState::Active,
        role_assignable: false,
    });
    let verifiers = directory.viewers.into_iter();
    let verifiers = verifiers.filter(|viewer| viewer.may_verify);
    let verifiers = verifiers.map(|viewer| VerifierConfig {
        tenant_id: viewer.tenant_id,
        subject_id: viewer.subject_id,
    });
    let config = config(users.collect(), groups.collect(), verifiers.collect());
    Service::from_config(config).expect("a valid directory")
}

#[tokio::test]
async fn the_plugin_passes_the_conformance_suite() {
    let source = conformance::Source::new()
        .with_role_mark()
        .with_visible_deletion();
    conformance::run(source, |groups| async {
        Arc::new(with_groups(groups)) as Arc<dyn IdentityResolverPluginBackend>
    })
    .await;
}

#[tokio::test]
async fn the_plugin_passes_the_conformance_suite_of_the_directory() {
    directory_conformance::run(|directory| async {
        Arc::new(with_directory(directory)) as Arc<dyn IdentityDirectoryPluginBackend>
    })
    .await;
}

#[test]
fn a_wrong_entry_is_refused_by_its_place() {
    let users = || vec![user(1, 5), user(1, 6), user(2, 6)];
    let with = |groups| config(users(), groups, Vec::new());
    let hidden_from =
        |subjects: &[u128]| HiddenFrom::Subjects(subjects.iter().copied().map(uuid).collect());
    let hidden_user = |subjects| {
        let mut hidden = user(1, 7);
        hidden.hidden_from = hidden_from(subjects);
        config(vec![user(1, 5), hidden], Vec::new(), Vec::new())
    };
    let hidden_group = |subjects| {
        let mut hidden = group(1, 7, &[]);
        hidden.hidden_from = hidden_from(subjects);
        with(vec![hidden])
    };
    for (config, message) in [
        (with(vec![group(0, 1, &[])]), "groups[0].tenant_id"),
        (
            with(vec![group(1, 1, &[]), group(1, 0, &[])]),
            "groups[1].id",
        ),
        (with(vec![group(1, 1, &[5, 0])]), "groups[0].members[1]"),
        (
            with(vec![group(1, 7, &[]), group(1, 7, &[])]),
            "groups[1].id is the id of groups[0]",
        ),
        // An answer names a group by its id alone.
        (
            with(vec![group(1, 7, &[]), group(2, 7, &[])]),
            "groups[1].id is the id of groups[0]",
        ),
        (
            with(vec![group(1, 7, &[5, 6, 5])]),
            "groups[0].members[2] is the user of members[0]",
        ),
        // One contract would know the member and the other one would not.
        (
            with(vec![group(1, 7, &[5, 8])]),
            "groups[0].members[1] is not in `users`",
        ),
        (
            with(vec![group(2, 7, &[5])]),
            "groups[0].members[0] is not in `users`",
        ),
        (
            config(vec![user(0, 5)], Vec::new(), Vec::new()),
            "users[0].tenant_id",
        ),
        (
            config(vec![user(1, 5), user(1, 0)], Vec::new(), Vec::new()),
            "users[1].id",
        ),
        (
            config(vec![user(1, 5), user(1, 5)], Vec::new(), Vec::new()),
            "users[1] is the user of users[0]",
        ),
        (hidden_user(&[5, 0]), "users[1].hidden_from[1]"),
        (
            hidden_user(&[5, 6, 5]),
            "users[1].hidden_from[2] is there twice",
        ),
        (hidden_group(&[0]), "groups[0].hidden_from[0]"),
        (
            config(users(), Vec::new(), vec![verifier(0, 5)]),
            "verifiers[0].tenant_id",
        ),
        (
            config(users(), Vec::new(), vec![verifier(1, 0)]),
            "verifiers[0].subject_id",
        ),
        (
            config(users(), Vec::new(), vec![verifier(1, 5), verifier(1, 5)]),
            "verifiers[1] is there twice",
        ),
    ] {
        let err = Service::from_config(config).err().expect(message);
        assert!(err.to_string().contains(message), "{err}");
    }
}

#[test]
fn a_user_can_be_in_several_groups_and_a_deployment_can_have_none() {
    let groups = vec![group(1, 7, &[5]), group(1, 8, &[5])];
    let service = Service::from_config(config(vec![user(1, 5)], groups, Vec::new()));
    let user = UserRef::new(TenantId(uuid(1)), UserId(uuid(5)));
    assert_eq!(service.expect("valid").groups_of(&user).len(), 2);

    let service = Service::from_config(config(Vec::new(), Vec::new(), Vec::new()));
    let service = service.expect("nobody");
    assert!(service.groups_of(&user).is_empty());
    assert!(!service.is_user(&user));
}

/// `hidden_from` is about viewers. The complete facts do not depend on it.
#[test]
fn a_hidden_group_is_in_the_complete_facts() {
    let mut hidden = group(1, 7, &[5]);
    hidden.hidden_from = HiddenFrom::Everyone;
    let mut member = user(1, 5);
    member.hidden_from = HiddenFrom::Everyone;
    let service = Service::from_config(config(vec![member], vec![hidden], Vec::new()));
    let service = service.expect("valid");
    let (tenant, id) = (TenantId(uuid(1)), UserGroupId(uuid(7)));

    let user = UserRef::new(tenant, UserId(uuid(5)));
    assert_eq!(service.groups_of(&user), [id]);
    let active = GetGroupStateResponse::new(UserGroupState::Active, true);
    assert_eq!(service.state_of(tenant, id), active);
    let viewer = ctx(1, 5);
    assert!(service.groups(&viewer, tenant, [id]).is_empty());
    assert!(service.users(&viewer, tenant, [user.user_id]).is_empty());
}

#[test]
fn a_record_can_be_hidden_from_nobody_from_some_and_from_everyone() {
    for (hidden_from, seen_by_5, seen_by_6) in [
        (HiddenFrom::Nobody, 1, 1),
        (HiddenFrom::Subjects(Vec::new()), 1, 1),
        (HiddenFrom::Subjects(vec![uuid(5)]), 0, 1),
        (HiddenFrom::Everyone, 0, 0),
    ] {
        let (mut user, mut group) = (user(1, 9), group(1, 7, &[]));
        user.hidden_from = hidden_from.clone();
        group.hidden_from = hidden_from;
        let service = Service::from_config(config(vec![user], vec![group], Vec::new()));
        let (service, tenant) = (service.expect("valid"), TenantId(uuid(1)));
        for (subject, expected) in [(5, seen_by_5), (6, seen_by_6)] {
            let viewer = ctx(1, subject);
            let found = service.users(&viewer, tenant, [UserId(uuid(9))]);
            assert_eq!(found.len(), expected);
            let found = service.groups(&viewer, tenant, [UserGroupId(uuid(7))]);
            assert_eq!(found.len(), expected);
        }
    }
}

/// The permission is one for a tenant and a subject together.
#[test]
fn a_verifier_may_verify_in_the_own_tenant_only() {
    let verifiers = vec![verifier(1, 5)];
    let service = Service::from_config(config(Vec::new(), Vec::new(), verifiers));
    let service = service.expect("valid");
    for (viewer, tenant, expected) in [
        (ctx(1, 5), 1, true),
        (ctx(1, 6), 1, false),
        (ctx(1, 5), 2, false),
        (ctx(2, 5), 1, false),
        (ctx(2, 5), 2, false),
    ] {
        assert_eq!(
            service.may_verify(&viewer, TenantId(uuid(tenant))),
            expected
        );
    }
}
