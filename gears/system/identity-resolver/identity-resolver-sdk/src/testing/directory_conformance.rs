//! The suite that every plugin of the identity directory passes.
//!
//! [`run`] takes a builder that turns a [`TestDirectory`] into a backend that holds
//! exactly those users and groups, and that gives the viewers in it exactly the
//! permissions that are written there: who may verify, and from whom each record is
//! hidden. Two viewers of one tenant do not see the same. It panics with the name of
//! the scenario that fails.
//!
//! ```ignore
//! #[tokio::test]
//! async fn directory_conformance() {
//!     identity_resolver_sdk::testing::directory_conformance::run(|directory| async move {
//!         Arc::new(my_plugin_with(directory)) as Arc<dyn IdentityDirectoryPluginBackend>
//!     })
//!     .await;
//! }
//! ```
//!
//! If your provider has one permission for all users of a tenant, take
//! [`run_without_hidden_users`] in place of [`run`].
//!
//! The viewers have no bearer. If your plugin needs one, let `build` return a wrapper
//! around it that adds the bearer of `ctx.subject_id()` to each context.
//!
//! [`failing_source`] is for a plugin with a source that can fail for some of the
//! records. The plugin sets up the failure, and the check does the rest.
//!
//! The suite cannot see two rules that a plugin must keep as well: a change is visible
//! at the next call, and the permission for `is_user_in_tenant` is checked before the
//! user is looked up. It sees only that the refusals are the same.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use toolkit_canonical_errors::{CanonicalError, Problem};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::{TestDirectory, TestGroupInfo, TestUser, TestViewer};
use crate::directory::{
    GetGroupsRequest, GetUsersRequest, GroupInfo, IdentityDirectoryPluginBackend,
    IsUserInTenantRequest, MAX_LOOKUP_IDS, UserInfo,
};
use crate::ids::{TenantId, UserGroupId, UserId, UserRef};

const HOME: TenantId = TenantId(id(0x1, 1));
const OTHER: TenantId = TenantId(id(0x1, 2));
/// Is not in the provider.
const NO_TENANT: TenantId = TenantId(id(0x1, 3));

/// Has every name.
const ALICE: UserId = UserId(id(0x2, 1));
/// Has only a username.
const BOB: UserId = UserId(id(0x2, 2));
/// Is in the tenant, and no viewer may see them, or each one with [`Users::AllVisible`].
const HIDDEN: UserId = UserId(id(0x2, 3));
/// Is only in [`OTHER`].
const ABROAD: UserId = UserId(id(0x2, 4));
const NOBODY: UserId = UserId(id(0x2, 5));
/// Is hidden from [`VIEWER`] and not from [`COLLEAGUE`], or from nobody with
/// [`Users::AllVisible`].
const PRIVATE: UserId = UserId(id(0x2, 6));

const STAFF: UserGroupId = UserGroupId(id(0x3, 1));
const ADMINS: UserGroupId = UserGroupId(id(0x3, 2));
const HIDDEN_GROUP: UserGroupId = UserGroupId(id(0x3, 3));
const GROUP_ABROAD: UserGroupId = UserGroupId(id(0x3, 4));
const NO_GROUP: UserGroupId = UserGroupId(id(0x3, 5));
/// Is hidden from [`VIEWER`] and not from [`COLLEAGUE`].
const PRIVATE_GROUP: UserGroupId = UserGroupId(id(0x3, 6));

/// May look up, and may not verify.
const VIEWER: TestViewer = TestViewer::new(id(0x5, 1), HOME);
/// The same, in the same tenant. Sees more than [`VIEWER`].
const COLLEAGUE: TestViewer = TestViewer::new(id(0x5, 2), HOME);
/// May look up and verify.
const VERIFIER: TestViewer = TestViewer::new(id(0x5, 3), HOME).with_verification();
/// The same in [`OTHER`], and nothing in [`HOME`].
const STRANGER: TestViewer = TestViewer::new(id(0x5, 4), OTHER).with_verification();
const EVERYBODY: [TestViewer; 4] = [VIEWER, COLLEAGUE, VERIFIER, STRANGER];

/// What the provider can decide about the users of a tenant.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Users {
    /// It can hide one of them from one viewer.
    SomeHidden,
    /// A viewer who may look up users of the tenant sees each of them.
    AllVisible,
}

/// A part of every name in the suite.
const NAME: &str = "conformance-name";

/// A fixed UUID of version 4 for the thing `n` of the kind `kind`.
const fn id(kind: u16, n: u64) -> Uuid {
    Uuid::from_fields(0x00c0_4f05, kind, 0x4000, &{
        let mut tail = n.to_be_bytes();
        tail[0] = 0x80;
        tail
    })
}

fn name(of: &str) -> String {
    format!("{NAME}-{of}")
}

fn alice() -> UserInfo {
    UserInfo::new(ALICE, HOME)
        .with_username(name("alice"))
        .with_first_name(name("first"))
        .with_last_name(name("last"))
        .with_display_name(name("shown"))
        .with_email(format!("{NAME}@example.com"))
}

fn bob() -> UserInfo {
    UserInfo::new(BOB, HOME).with_username(name("bob"))
}

fn alice_abroad() -> UserInfo {
    UserInfo::new(ALICE, OTHER).with_username(name("alice-abroad"))
}

fn abroad() -> UserInfo {
    UserInfo::new(ABROAD, OTHER).with_username(name("abroad"))
}

fn hidden() -> UserInfo {
    UserInfo::new(HIDDEN, HOME).with_username(name("hidden"))
}

fn private() -> UserInfo {
    UserInfo::new(PRIVATE, HOME).with_username(name("private"))
}

fn private_group() -> GroupInfo {
    GroupInfo::new(PRIVATE_GROUP, HOME, name("private-group"))
}

fn directory(of: Users) -> TestDirectory {
    let (mut hidden, mut private) = (TestUser::new(hidden()), TestUser::new(private()));
    if of == Users::SomeHidden {
        hidden = hidden.hidden_from(&EVERYBODY);
        private = private.hidden_from([&VIEWER]);
    }
    let hidden_group = GroupInfo::new(HIDDEN_GROUP, HOME, name("hidden-group"));
    TestDirectory::new()
        .with_users([
            TestUser::new(alice()),
            TestUser::new(bob()),
            hidden,
            private,
            TestUser::new(alice_abroad()),
            TestUser::new(abroad()),
        ])
        .with_groups([
            TestGroupInfo::new(GroupInfo::new(STAFF, HOME, name("staff"))),
            TestGroupInfo::new(GroupInfo::new(ADMINS, HOME, name("admins"))),
            TestGroupInfo::new(hidden_group).hidden_from(&EVERYBODY),
            TestGroupInfo::new(private_group()).hidden_from([&VIEWER]),
            TestGroupInfo::new(GroupInfo::new(GROUP_ABROAD, OTHER, name("group-abroad"))),
        ])
        .with_viewers(EVERYBODY)
}

/// As many users and groups of [`HOME`] as one lookup can have.
fn full_directory() -> TestDirectory {
    let numbers = || (0_u64..).take(MAX_LOOKUP_IDS);
    let name = name("one-of-many");
    let user = |n| UserInfo::new(UserId(id(0x6, n)), HOME).with_username(name.as_str());
    let group = |n| GroupInfo::new(UserGroupId(id(0x7, n)), HOME, name.as_str());
    TestDirectory::new()
        .with_users(numbers().map(user))
        .with_groups(numbers().map(group))
        .with_viewers([VIEWER])
}

/// Runs the whole suite against the backends of `build`.
///
/// # Panics
///
/// When a backend answers a scenario differently from the contract.
pub async fn run<F, Fut>(build: F)
where
    F: Fn(TestDirectory) -> Fut,
    Fut: Future<Output = Arc<dyn IdentityDirectoryPluginBackend>>,
{
    suite(build, Users::SomeHidden).await;
}

/// The suite for a provider with one permission for all users of a tenant: a viewer who
/// may look up users there sees each of them. No user in the directories is hidden, and
/// the backends must hide none. Everything else is as in [`run`], also for the groups.
///
/// Say in the documentation of the plugin that it cannot hide a single user.
///
/// # Panics
///
/// As [`run`].
pub async fn run_without_hidden_users<F, Fut>(build: F)
where
    F: Fn(TestDirectory) -> Fut,
    Fut: Future<Output = Arc<dyn IdentityDirectoryPluginBackend>>,
{
    suite(build, Users::AllVisible).await;
}

async fn suite<F, Fut>(build: F, of: Users)
where
    F: Fn(TestDirectory) -> Fut,
    Fut: Future<Output = Arc<dyn IdentityDirectoryPluginBackend>>,
{
    let backend = build(directory(of)).await;
    let backend = backend.as_ref();
    users(backend).await;
    hidden_users(backend, of).await;
    groups(backend).await;
    another_tenant(backend).await;
    verification(backend, of).await;
    verification_without_the_permission(backend).await;
    a_tenant_that_the_viewer_may_not_read(backend).await;

    // A new backend for each order: whoever asks first can fill a cache.
    for order in [[VIEWER, COLLEAGUE], [COLLEAGUE, VIEWER]] {
        let backend = build(directory(of)).await;
        two_viewers_of_one_tenant(backend.as_ref(), order, of).await;
    }

    let nothing = build(TestDirectory::new().with_viewers([VIEWER])).await;
    let scenario = "a provider without users and groups";
    assert_users(nothing.as_ref(), &VIEWER, HOME, &[ALICE], &[], scenario).await;
    assert_groups(nothing.as_ref(), &VIEWER, HOME, &[STAFF], &[], scenario).await;

    let full = full_directory();
    let backend = build(full.clone()).await;
    let scenario = "a lookup with the maximum of ids";
    let all: Vec<_> = full.users.into_iter().map(|user| user.info).collect();
    let ids: Vec<_> = all.iter().map(|user| user.id).collect();
    assert_users(backend.as_ref(), &VIEWER, HOME, &ids, &all, scenario).await;
    let all: Vec<_> = full.groups.into_iter().map(|group| group.info).collect();
    let ids: Vec<_> = all.iter().map(|group| group.id).collect();
    assert_groups(backend.as_ref(), &VIEWER, HOME, &ids, &all, scenario).await;
}

/// A source that fails for some of its records, for [`failing_source`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FailingSource {
    /// Somebody who may look up and verify all of them.
    pub viewer: SecurityContext,
    /// The tenant of all of them.
    pub tenant_id: TenantId,
    /// A user that the source can read, and one that it cannot.
    pub users: [UserId; 2],
    /// A group that the source can read, and one that it cannot.
    pub groups: [UserGroupId; 2],
}

impl FailingSource {
    /// A source of the tenant `tenant_id` that can read the first one of `users` and of
    /// `groups` and fails for the second one. `viewer` may look up and verify all of
    /// them.
    #[must_use]
    pub const fn new(
        viewer: SecurityContext,
        tenant_id: TenantId,
        users: [UserId; 2],
        groups: [UserGroupId; 2],
    ) -> Self {
        Self {
            viewer,
            tenant_id,
            users,
            groups,
        }
    }
}

/// Checks a backend whose source fails for a part of the records: a lookup that
/// touches this part is an error, and not an answer without it. For the user that
/// cannot be read, `is_user_in_tenant` is an error too, and not `false`.
///
/// # Panics
///
/// When the backend gives an answer there, or cannot read the other records.
pub async fn failing_source(backend: &dyn IdentityDirectoryPluginBackend, source: &FailingSource) {
    let (ctx, tenant_id) = (|| source.viewer.clone(), source.tenant_id);

    let request = GetUsersRequest::new(tenant_id, source.users[..1].iter().copied());
    let alone = backend.get_users(ctx(), request).await;
    let alone = alone.unwrap_or_else(|err| panic!("the user that can be read: {err:?}"));
    assert_eq!(alone.users.len(), 1, "the user that can be read");
    let request = GetUsersRequest::new(tenant_id, source.users);
    if let Ok(answer) = backend.get_users(ctx(), request).await {
        panic!(
            "a source that fails for a part of the users is an error, and not {} of 2 users",
            answer.users.len()
        );
    }

    let request = GetGroupsRequest::new(tenant_id, source.groups[..1].iter().copied());
    let alone = backend.get_groups(ctx(), request).await;
    let alone = alone.unwrap_or_else(|err| panic!("the group that can be read: {err:?}"));
    assert_eq!(alone.groups.len(), 1, "the group that can be read");
    let request = GetGroupsRequest::new(tenant_id, source.groups);
    if let Ok(answer) = backend.get_groups(ctx(), request).await {
        panic!(
            "a source that fails for a part of the groups is an error, and not {} of 2 groups",
            answer.groups.len()
        );
    }

    let request = IsUserInTenantRequest::new(UserRef::new(tenant_id, source.users[1]));
    if let Ok(answer) = backend.is_user_in_tenant(ctx(), request).await {
        panic!(
            "a verification that the source cannot do is an error, and not {}",
            answer.in_tenant
        );
    }
}

async fn assert_users(
    backend: &dyn IdentityDirectoryPluginBackend,
    viewer: &TestViewer,
    tenant_id: TenantId,
    ids: &[UserId],
    expected: &[UserInfo],
    scenario: &str,
) {
    let request = GetUsersRequest::new(tenant_id, ids.iter().copied());
    let answer = backend.get_users(viewer.context(), request).await;
    let found = answer
        .unwrap_or_else(|err| panic!("{scenario}: {err:?}"))
        .users;
    let count = found.len();
    let found: BTreeMap<_, _> = found.into_iter().map(|user| (user.id.0, user)).collect();
    assert_eq!(found.len(), count, "{scenario}: a user is there twice");
    let expected = expected.iter().map(|user| (user.id.0, user.clone()));
    assert!(
        found == expected.collect(),
        "{scenario}: other users or other names, {count} records"
    );
}

async fn assert_groups(
    backend: &dyn IdentityDirectoryPluginBackend,
    viewer: &TestViewer,
    tenant_id: TenantId,
    ids: &[UserGroupId],
    expected: &[GroupInfo],
    scenario: &str,
) {
    let request = GetGroupsRequest::new(tenant_id, ids.iter().copied());
    let answer = backend.get_groups(viewer.context(), request).await;
    let found = answer
        .unwrap_or_else(|err| panic!("{scenario}: {err:?}"))
        .groups;
    let count = found.len();
    let found: BTreeMap<_, _> = found.into_iter().map(|group| (group.id.0, group)).collect();
    assert_eq!(found.len(), count, "{scenario}: a group is there twice");
    let expected = expected.iter().map(|group| (group.id.0, group.clone()));
    assert!(
        found == expected.collect(),
        "{scenario}: other groups or other names, {count} records"
    );
}

async fn users(backend: &dyn IdentityDirectoryPluginBackend) {
    for (viewer, tenant_id, ids, expected, scenario) in [
        (
            &VIEWER,
            HOME,
            &[ALICE][..],
            &[alice()][..],
            "a user with every name",
        ),
        (
            &VIEWER,
            HOME,
            &[BOB],
            &[bob()],
            "a user with a username only: no other name is made up",
        ),
        (&VIEWER, HOME, &[NOBODY], &[], "a missing user"),
        (
            &VIEWER,
            HOME,
            &[ABROAD],
            &[],
            "a user of another tenant is not in this one",
        ),
        (
            &VIEWER,
            HOME,
            &[NOBODY, ALICE, ABROAD, BOB],
            &[alice(), bob()],
            "a lookup with found and missing users",
        ),
        (
            &STRANGER,
            OTHER,
            &[ALICE, BOB],
            &[alice_abroad()],
            "the same user id in another tenant is another user",
        ),
    ] {
        assert_users(backend, viewer, tenant_id, ids, expected, scenario).await;
    }
}

async fn hidden_users(backend: &dyn IdentityDirectoryPluginBackend, of: Users) {
    let (expected, scenario) = match of {
        Users::SomeHidden => (vec![], "a hidden user"),
        Users::AllVisible => (vec![hidden()], "a user whom every viewer may see"),
    };
    assert_users(backend, &VIEWER, HOME, &[HIDDEN], &expected, scenario).await;
    let ids = [NOBODY, ALICE, HIDDEN, ABROAD, BOB];
    let expected = [vec![alice(), bob()], expected].concat();
    let scenario = format!("{scenario} among found and missing ones");
    assert_users(backend, &VIEWER, HOME, &ids, &expected, &scenario).await;
}

async fn groups(backend: &dyn IdentityDirectoryPluginBackend) {
    let staff = GroupInfo::new(STAFF, HOME, name("staff"));
    let admins = GroupInfo::new(ADMINS, HOME, name("admins"));
    let abroad = GroupInfo::new(GROUP_ABROAD, OTHER, name("group-abroad"));
    for (viewer, tenant_id, ids, expected, scenario) in [
        (
            &VIEWER,
            HOME,
            &[STAFF][..],
            std::slice::from_ref(&staff),
            "a group",
        ),
        (&VIEWER, HOME, &[NO_GROUP], &[], "a missing group"),
        (&VIEWER, HOME, &[HIDDEN_GROUP], &[], "a hidden group"),
        (
            &VIEWER,
            HOME,
            &[GROUP_ABROAD],
            &[],
            "a group of another tenant is not in this one",
        ),
        (
            &VIEWER,
            HOME,
            &[NO_GROUP, STAFF, HIDDEN_GROUP, GROUP_ABROAD, ADMINS],
            &[staff.clone(), admins],
            "a lookup with found, missing and hidden groups",
        ),
        (
            &STRANGER,
            OTHER,
            &[GROUP_ABROAD, STAFF],
            &[abroad],
            "a group in its own tenant",
        ),
    ] {
        assert_groups(backend, viewer, tenant_id, ids, expected, scenario).await;
    }
}

/// The provider decides by the viewer and not only by their tenant. Nothing that one
/// viewer sees or does not see changes the answer for the next one.
async fn two_viewers_of_one_tenant(
    backend: &dyn IdentityDirectoryPluginBackend,
    order: [TestViewer; 2],
    of: Users,
) {
    for viewer in order {
        let sees_all = viewer == COLLEAGUE;
        let scenario = if sees_all {
            "a viewer who may see what another viewer of the tenant may not"
        } else {
            "a viewer who may not see what another viewer of the tenant may"
        };
        let (mut users, mut groups) = (vec![alice()], Vec::new());
        if sees_all || of == Users::AllVisible {
            users.push(private());
        }
        if sees_all {
            groups.push(private_group());
        }
        let ids = [ALICE, PRIVATE];
        assert_users(backend, &viewer, HOME, &ids, &users, scenario).await;
        assert_groups(backend, &viewer, HOME, &[PRIVATE_GROUP], &groups, scenario).await;
    }
}

/// The refusal `answer` as it goes over the wire. It has no id and no name.
fn refusal<T>(answer: Result<T, CanonicalError>, scenario: &str) -> String {
    match answer {
        Ok(_) => panic!("{scenario}: an answer, and not `PermissionDenied`"),
        Err(err @ CanonicalError::PermissionDenied { .. }) => {
            let text = format!("{err:?} {err} {:?}", Problem::from(err.clone()));
            assert!(!text.contains(NAME), "{scenario}: a name is in the error");
            for user in [ALICE, HIDDEN, NOBODY] {
                assert!(
                    !text.contains(&user.0.to_string()),
                    "{scenario}: the id of a user is in the error"
                );
            }
            text
        }
        Err(err) => panic!("{scenario}: not `PermissionDenied`: {err:?}"),
    }
}

/// `refusals` say the same about a known, a hidden and a missing record.
fn assert_same(refusals: &[String], scenario: &str) {
    assert!(
        refusals.windows(2).all(|pair| pair[0] == pair[1]),
        "{scenario}: the refusal says whether the record exists"
    );
}

/// The viewer may not use an operation in the tenant at all.
async fn another_tenant(backend: &dyn IdentityDirectoryPluginBackend) {
    let scenario = "a lookup of users by a viewer without the permission";
    let mut refusals = Vec::new();
    for user in [ALICE, HIDDEN, NOBODY] {
        let request = GetUsersRequest::new(HOME, [user]);
        let answer = backend.get_users(STRANGER.context(), request).await;
        refusals.push(refusal(answer, scenario));
    }
    assert_same(&refusals, scenario);

    let scenario = "a lookup of groups by a viewer without the permission";
    let mut refusals = Vec::new();
    for group in [STAFF, HIDDEN_GROUP, NO_GROUP] {
        let request = GetGroupsRequest::new(HOME, [group]);
        let answer = backend.get_groups(STRANGER.context(), request).await;
        refusals.push(refusal(answer, scenario));
    }
    assert_same(&refusals, scenario);
}

/// A tenant that is there and one that is not give the same refusal. Otherwise it says
/// which tenants there are.
async fn a_tenant_that_the_viewer_may_not_read(backend: &dyn IdentityDirectoryPluginBackend) {
    let scenario = "a question about a tenant that the viewer may not read, or an unknown one";
    let (mut of_users, mut of_groups, mut verified) = (Vec::new(), Vec::new(), Vec::new());
    for tenant_id in [OTHER, NO_TENANT] {
        let ctx = || VERIFIER.context();
        let request = GetUsersRequest::new(tenant_id, [ALICE]);
        of_users.push(refusal(backend.get_users(ctx(), request).await, scenario));
        let request = GetGroupsRequest::new(tenant_id, [GROUP_ABROAD]);
        of_groups.push(refusal(backend.get_groups(ctx(), request).await, scenario));
        let request = IsUserInTenantRequest::new(UserRef::new(tenant_id, ALICE));
        let answer = backend.is_user_in_tenant(ctx(), request).await;
        verified.push(refusal(answer, scenario));
    }
    for refusals in [of_users, of_groups, verified] {
        assert!(
            refusals[0] == refusals[1],
            "{scenario}: the refusal says whether the tenant exists"
        );
    }
}

async fn verification(backend: &dyn IdentityDirectoryPluginBackend, of: Users) {
    let ask = |user| {
        let request = IsUserInTenantRequest::new(UserRef::new(HOME, user));
        backend.is_user_in_tenant(VERIFIER.context(), request)
    };
    for (user, expected, scenario) in [
        (ALICE, true, "the verification of a user of the tenant"),
        (NOBODY, false, "the verification of a missing user"),
        (
            ABROAD,
            false,
            "the verification of a user of another tenant",
        ),
    ] {
        let answer = ask(user).await;
        let answer = answer.unwrap_or_else(|err| panic!("{scenario}: {err:?}"));
        assert_eq!(answer.in_tenant, expected, "{scenario}");
    }
    // The user is there. A provider that does not want to say so gives an error, but only
    // for a user who is hidden.
    match ask(HIDDEN).await {
        Ok(answer) => assert!(
            answer.in_tenant,
            "the verification of a hidden user says that they are not there"
        ),
        Err(err) => assert!(
            of == Users::SomeHidden,
            "the verification of a user whom every viewer may see: {err:?}"
        ),
    }
}

async fn verification_without_the_permission(backend: &dyn IdentityDirectoryPluginBackend) {
    for (viewer, scenario) in [
        (&VIEWER, "a verification without the permission of its own"),
        (&STRANGER, "a verification by a viewer of another tenant"),
    ] {
        let mut refusals = Vec::new();
        for user in [ALICE, HIDDEN, NOBODY] {
            let request = IsUserInTenantRequest::new(UserRef::new(HOME, user));
            let answer = backend.is_user_in_tenant(viewer.context(), request).await;
            refusals.push(refusal(answer, scenario));
        }
        assert_same(&refusals, scenario);
    }
}
