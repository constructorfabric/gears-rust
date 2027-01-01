//! The suite that every plugin of the identity resolver passes.
//!
//! [`run`] takes a builder that turns a [`TestRecords`] into a backend that holds
//! exactly those users, and that gives the viewers in it exactly the permissions that
//! are written there: who may look up, who may verify, and from whom each user is hidden.
//! Two viewers of one tenant do not see the same. It panics with the name of the scenario
//! that fails.
//!
//! ```ignore
//! #[tokio::test]
//! async fn conformance() {
//!     identity_resolver_sdk::testing::conformance::run(|records| async move {
//!         Arc::new(my_plugin_with(records)) as Arc<dyn IdentityResolverPluginBackend>
//!     })
//!     .await;
//! }
//! ```
//!
//! [`run`] has every rule. [`Suite`] can leave two of them out, for a provider that cannot
//! keep them. The documentation of the plugin says so:
//!
//! ```ignore
//! Suite::new().without_hidden_users().run(build).await;
//! ```
//!
//! The viewers have no bearer. If your plugin needs one, let `build` return a wrapper
//! around it that adds the bearer of `ctx.subject_id()` to each context.
//!
//! [`failing_provider`] is for a plugin with a provider that can fail for some of the
//! records. The plugin sets up the failure, and the check does the rest.
//!
//! # The records
//!
//! The provider must be able to hold these users:
//!
//! - every user has a username, and no two users of a tenant have the same one;
//! - one user has a first name, a last name, a display name and an e-mail address too. The
//!   display name is the first name, a space and the last name;
//! - the other users have no first name, no last name and no address, and all but one of
//!   them have no display name;
//! - one user id is in two tenants, as two different users;
//! - one tenant has [`MAX_LOOKUP_IDS`] users.
//!
//! One user has a display name and no first or last name. The provider need not hold this
//! display name: one that forms it from the first and the last name shows none for this user.
//! The suite accepts the stored name and none. It refuses a first or a last name that is made
//! up from it.
//!
//! # What the suite cannot see
//!
//! A plugin must test these rules of [`IdentityResolverPluginBackend`] itself:
//!
//! - a change is visible at the next call;
//! - a display name that the provider holds is given as it is. The suite accepts a user
//!   without one, so it does not find a plugin that leaves it out or forms another one;
//! - the permission for an operation is checked before the user is looked up. The suite
//!   sees only that the refusals are the same;
//! - `Unauthenticated` is only about the credential of the viewer;
//! - no name, no address and no id of a user is in a log line;
//! - the plugin ends its work within a time limit of its own;
//! - the plugin asks no service that itself calls the resolver.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use toolkit_canonical_errors::{CanonicalError, Problem};
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::{TestRecords, TestUser, TestViewer};
use crate::contract::IdentityResolverPluginBackend;
use crate::ids::{TenantId, UserId};
use crate::models::{GetUsersRequest, IsUserInTenantRequest, MAX_LOOKUP_IDS, UserInfo};

const HOME: TenantId = TenantId(id(0x1, 1));
const OTHER: TenantId = TenantId(id(0x1, 2));
/// Is not in the provider.
const NO_TENANT: TenantId = TenantId(id(0x1, 3));

/// Has every name.
const ALICE: UserId = UserId(id(0x2, 1));
/// Has only a username.
const BOB: UserId = UserId(id(0x2, 2));
/// Is in the tenant, and no viewer may see them, or each one with
/// [`Suite::without_hidden_users`].
const HIDDEN: UserId = UserId(id(0x2, 3));
/// Is only in [`OTHER`].
const ABROAD: UserId = UserId(id(0x2, 4));
const NOBODY: UserId = UserId(id(0x2, 5));
/// Is hidden from [`VIEWER`] and not from [`COLLEAGUE`], or from nobody with
/// [`Suite::without_hidden_users`].
const PRIVATE: UserId = UserId(id(0x2, 6));
/// Has only a username and a display name. See [`a_display_name_without_other_names`].
const CAROL: UserId = UserId(id(0x2, 7));

/// May look up, and may not verify.
const VIEWER: TestViewer = TestViewer::new(id(0x5, 1), HOME);
/// The same, in the same tenant. Sees more than [`VIEWER`].
const COLLEAGUE: TestViewer = TestViewer::new(id(0x5, 2), HOME);
/// May look up and verify.
const VERIFIER: TestViewer = TestViewer::new(id(0x5, 3), HOME).with_verification();
/// The same in [`OTHER`], and nothing in [`HOME`].
const STRANGER: TestViewer = TestViewer::new(id(0x5, 4), OTHER).with_verification();
/// May verify, and may not look up: neither of the two permissions stands in for the other.
/// Is not in the records with [`Suite::without_lookup_permission`].
const GUEST: TestViewer = TestViewer::new(id(0x5, 5), HOME)
    .without_lookup()
    .with_verification();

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
    let (first, last) = (name("first"), name("last"));
    UserInfo::new(ALICE, HOME)
        .with_username(name("alice"))
        .with_display_name(format!("{first} {last}"))
        .with_first_name(first)
        .with_last_name(last)
        .with_email(format!("{NAME}@example.com"))
}

fn bob() -> UserInfo {
    UserInfo::new(BOB, HOME).with_username(name("bob"))
}

fn carol() -> UserInfo {
    UserInfo::new(CAROL, HOME)
        .with_username(name("carol"))
        .with_display_name(name("carol shown"))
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

fn records(suite: Suite) -> TestRecords {
    let mut viewers = vec![VIEWER, COLLEAGUE, VERIFIER, STRANGER];
    if !suite.everybody_looks_up {
        viewers.push(GUEST);
    }
    let (mut hidden, mut private) = (TestUser::new(hidden()), TestUser::new(private()));
    if !suite.all_visible {
        hidden = hidden.hidden_from(&viewers);
        private = private.hidden_from([&VIEWER]);
    }
    TestRecords::new()
        .with_users([
            TestUser::new(alice()),
            TestUser::new(bob()),
            hidden,
            private,
            TestUser::new(alice_abroad()),
            TestUser::new(abroad()),
            TestUser::new(carol()),
        ])
        .with_viewers(viewers)
}

/// As many users of [`HOME`] as one lookup can have.
fn full_records() -> TestRecords {
    let numbers = (0_u64..).take(MAX_LOOKUP_IDS);
    let username = |n| name(&format!("one-of-many-{n}"));
    let user = |n| UserInfo::new(UserId(id(0x6, n)), HOME).with_username(username(n));
    TestRecords::new()
        .with_users(numbers.map(user))
        .with_viewers([VIEWER])
}

/// Runs the suite with every rule against the backends of `build`.
///
/// # Panics
///
/// When a backend answers a scenario differently from the contract.
pub async fn run<F, Fut>(build: F)
where
    F: Fn(TestRecords) -> Fut,
    Fut: Future<Output = Arc<dyn IdentityResolverPluginBackend>>,
{
    Suite::new().run(build).await;
}

/// The suite, from which a provider can leave rules out that it cannot keep. A new one has
/// every rule, as [`run`].
#[derive(Debug, Clone, Copy, Default)]
pub struct Suite {
    /// See [`Self::without_hidden_users`].
    all_visible: bool,
    /// See [`Self::without_lookup_permission`].
    everybody_looks_up: bool,
}

impl Suite {
    /// The suite with every rule.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            all_visible: false,
            everybody_looks_up: false,
        }
    }

    /// For a provider with one permission for all users of a tenant: a viewer who may look
    /// up users there sees each of them. No user that the suite gives to `build` is hidden,
    /// and the backends must hide none.
    ///
    /// Say in the documentation of the plugin that it cannot hide a single user.
    #[must_use]
    pub const fn without_hidden_users(mut self) -> Self {
        self.all_visible = true;
        self
    }

    /// For a provider without a permission for `get_users`: every subject of a tenant may
    /// look up the users of that tenant. Every viewer that the suite gives to `build` may
    /// do so. A viewer of another tenant is still refused.
    ///
    /// Say in the documentation of the plugin that every subject of a tenant may look up
    /// its users.
    #[must_use]
    pub const fn without_lookup_permission(mut self) -> Self {
        self.everybody_looks_up = true;
        self
    }

    /// Runs the suite against the backends of `build`.
    ///
    /// # Panics
    ///
    /// As [`run`].
    pub async fn run<F, Fut>(self, build: F)
    where
        F: Fn(TestRecords) -> Fut,
        Fut: Future<Output = Arc<dyn IdentityResolverPluginBackend>>,
    {
        let backend = build(records(self)).await;
        let backend = backend.as_ref();
        users(backend).await;
        a_display_name_without_other_names(backend).await;
        hidden_users(backend, self).await;
        lookup_without_the_permission(backend, self).await;
        verification(backend, self).await;
        verification_without_the_permission(backend).await;
        a_tenant_that_the_viewer_may_not_read(backend).await;

        // A new backend for each order: whoever asks first can fill a cache.
        for order in [[VIEWER, COLLEAGUE], [COLLEAGUE, VIEWER]] {
            let backend = build(records(self)).await;
            two_viewers_of_one_tenant(backend.as_ref(), order, self).await;
        }

        let nothing = build(TestRecords::new().with_viewers([VIEWER])).await;
        let scenario = "a provider without users";
        assert_users(nothing.as_ref(), &VIEWER, HOME, &[ALICE], &[], scenario).await;

        let full = full_records();
        let backend = build(full.clone()).await;
        let scenario = "a lookup with the maximum of ids";
        let all: Vec<_> = full.users.into_iter().map(|user| user.info).collect();
        let ids: Vec<_> = all.iter().map(|user| user.id).collect();
        assert_users(backend.as_ref(), &VIEWER, HOME, &ids, &all, scenario).await;
    }
}

/// A provider that fails for some of its users, for [`failing_provider`].
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FailingProvider {
    /// Somebody who may look up and verify all of them.
    pub viewer: SecurityContext,
    /// The tenant of all of them.
    pub tenant_id: TenantId,
    /// A user that the provider can read, and one that it cannot.
    pub users: [UserId; 2],
}

impl FailingProvider {
    /// A provider of the tenant `tenant_id` that can read the first one of `users` and
    /// fails for the second one. `viewer` may look up and verify both.
    #[must_use]
    pub const fn new(viewer: SecurityContext, tenant_id: TenantId, users: [UserId; 2]) -> Self {
        Self {
            viewer,
            tenant_id,
            users,
        }
    }
}

/// Checks a backend whose provider fails for a part of the users: a lookup that
/// touches this part is an outage, and not an answer without it. For the user that cannot
/// be read, `is_user_in_tenant` is an outage too, and not `false`.
///
/// An outage is `ServiceUnavailable`, or `DeadlineExceeded` for a provider that was too
/// slow: the resolver turns the second one into the first. Another error is wrong. For
/// example, an outage that is reported as `PermissionDenied` looks like a missing
/// permission of the viewer.
///
/// # Panics
///
/// When the backend gives an answer or another error there, or cannot read the other user.
pub async fn failing_provider(
    backend: &dyn IdentityResolverPluginBackend,
    provider: &FailingProvider,
) {
    let (ctx, tenant_id) = (|| provider.viewer.clone(), provider.tenant_id);

    let request = GetUsersRequest::new(tenant_id, provider.users[..1].iter().copied());
    let alone = backend.get_users(ctx(), request).await;
    let alone = alone.unwrap_or_else(|err| panic!("the user that can be read: {err:?}"));
    assert_eq!(alone.users.len(), 1, "the user that can be read");
    let request = GetUsersRequest::new(tenant_id, provider.users);
    let answer = backend.get_users(ctx(), request).await;
    let answer = answer.map(|answer| format!("{} of 2 users", answer.users.len()));
    assert_outage(answer, "a provider that fails for a part of the users");

    let request = IsUserInTenantRequest::new(tenant_id, provider.users[1]);
    let answer = backend.is_user_in_tenant(ctx(), request).await;
    let answer = answer.map(|answer| answer.in_tenant.to_string());
    assert_outage(answer, "a verification that the provider cannot do");
}

/// `answer` is one of the two errors for an outage. An answer comes as the text that says
/// what it is.
fn assert_outage(answer: Result<String, CanonicalError>, scenario: &str) {
    let instead = match answer {
        Err(
            CanonicalError::ServiceUnavailable { .. } | CanonicalError::DeadlineExceeded { .. },
        ) => {
            return;
        }
        Err(err) => format!("{err:?}"),
        Ok(answer) => answer,
    };
    panic!("{scenario} is `ServiceUnavailable` or `DeadlineExceeded`, and not {instead}");
}

async fn assert_users(
    backend: &dyn IdentityResolverPluginBackend,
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

async fn users(backend: &dyn IdentityResolverPluginBackend) {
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

/// A provider can form the display name from the first and the last name. Then it has none
/// for [`CAROL`], and that is right too. The rest of the record is compared as usual.
async fn a_display_name_without_other_names(backend: &dyn IdentityResolverPluginBackend) {
    let scenario =
        "a user with a username and a display name only: no first or last name is made up";
    let request = GetUsersRequest::new(HOME, [CAROL]);
    let answer = backend.get_users(VIEWER.context(), request).await;
    let found = answer
        .unwrap_or_else(|err| panic!("{scenario}: {err:?}"))
        .users;
    let mut without_display_name = carol();
    without_display_name.display_name = None;
    assert!(
        found == [carol()] || found == [without_display_name],
        "{scenario}: other users or other names, {} records",
        found.len()
    );
}

async fn hidden_users(backend: &dyn IdentityResolverPluginBackend, suite: Suite) {
    let (expected, scenario) = if suite.all_visible {
        (vec![hidden()], "a user whom every viewer may see")
    } else {
        (vec![], "a hidden user")
    };
    assert_users(backend, &VIEWER, HOME, &[HIDDEN], &expected, scenario).await;
    let ids = [NOBODY, ALICE, HIDDEN, ABROAD, BOB];
    let expected = [vec![alice(), bob()], expected].concat();
    let scenario = format!("{scenario} among found and missing ones");
    assert_users(backend, &VIEWER, HOME, &ids, &expected, &scenario).await;
}

/// The provider decides by the viewer and not only by their tenant. Nothing that one
/// viewer sees or does not see changes the answer for the next one.
async fn two_viewers_of_one_tenant(
    backend: &dyn IdentityResolverPluginBackend,
    order: [TestViewer; 2],
    suite: Suite,
) {
    for viewer in order {
        let sees_all = viewer == COLLEAGUE;
        let scenario = if sees_all {
            "a viewer who may see what another viewer of the tenant may not"
        } else {
            "a viewer who may not see what another viewer of the tenant may"
        };
        let mut users = vec![alice()];
        if sees_all || suite.all_visible {
            users.push(private());
        }
        let ids = [ALICE, PRIVATE];
        assert_users(backend, &viewer, HOME, &ids, &users, scenario).await;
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

/// `refusals` say the same about a known, a hidden and a missing user.
fn assert_same(refusals: &[String], scenario: &str) {
    assert!(
        refusals.windows(2).all(|pair| pair[0] == pair[1]),
        "{scenario}: the refusal says whether the user exists"
    );
}

/// The tenant of the viewer alone does not give the permission.
async fn lookup_without_the_permission(backend: &dyn IdentityResolverPluginBackend, suite: Suite) {
    let mut viewers = vec![(STRANGER, "a lookup by a viewer of another tenant")];
    if !suite.everybody_looks_up {
        let scenario = "a lookup by a viewer of the tenant without the permission";
        viewers.push((GUEST, scenario));
    }
    for (viewer, scenario) in viewers {
        let mut refusals = Vec::new();
        for user in [ALICE, HIDDEN, NOBODY] {
            let request = GetUsersRequest::new(HOME, [user]);
            let answer = backend.get_users(viewer.context(), request).await;
            refusals.push(refusal(answer, scenario));
        }
        assert_same(&refusals, scenario);
    }
}

/// A tenant that is there and one that is not give the same refusal. Otherwise it says
/// which tenants there are.
async fn a_tenant_that_the_viewer_may_not_read(backend: &dyn IdentityResolverPluginBackend) {
    let scenario = "a question about a tenant that the viewer may not read, or an unknown one";
    let (mut of_users, mut verified) = (Vec::new(), Vec::new());
    for tenant_id in [OTHER, NO_TENANT] {
        let ctx = || VERIFIER.context();
        let request = GetUsersRequest::new(tenant_id, [ALICE]);
        of_users.push(refusal(backend.get_users(ctx(), request).await, scenario));
        let request = IsUserInTenantRequest::new(tenant_id, ALICE);
        let answer = backend.is_user_in_tenant(ctx(), request).await;
        verified.push(refusal(answer, scenario));
    }
    for refusals in [of_users, verified] {
        assert!(
            refusals[0] == refusals[1],
            "{scenario}: the refusal says whether the tenant exists"
        );
    }
}

async fn verification(backend: &dyn IdentityResolverPluginBackend, suite: Suite) {
    let ask = |viewer: TestViewer, user| {
        let request = IsUserInTenantRequest::new(HOME, user);
        backend.is_user_in_tenant(viewer.context(), request)
    };
    let mut questions = vec![
        (
            VERIFIER,
            ALICE,
            true,
            "the verification of a user of the tenant",
        ),
        (
            VERIFIER,
            NOBODY,
            false,
            "the verification of a missing user",
        ),
        (
            VERIFIER,
            ABROAD,
            false,
            "the verification of a user of another tenant",
        ),
    ];
    if !suite.everybody_looks_up {
        let scenario = "a verification by a viewer who may not look up";
        questions.push((GUEST, ALICE, true, scenario));
    }
    for (viewer, user, expected, scenario) in questions {
        let answer = ask(viewer, user).await;
        let answer = answer.unwrap_or_else(|err| panic!("{scenario}: {err:?}"));
        assert_eq!(answer.in_tenant, expected, "{scenario}");
    }
    // The user is there. A provider that does not want to say so gives an error, but only
    // for a user who is hidden.
    match ask(VERIFIER, HIDDEN).await {
        Ok(answer) => assert!(
            answer.in_tenant,
            "the verification of a hidden user says that they are not there"
        ),
        Err(err) => assert!(
            !suite.all_visible,
            "the verification of a user whom every viewer may see: {err:?}"
        ),
    }
}

async fn verification_without_the_permission(backend: &dyn IdentityResolverPluginBackend) {
    for (viewer, scenario) in [
        (&VIEWER, "a verification without the permission of its own"),
        (&STRANGER, "a verification by a viewer of another tenant"),
    ] {
        let mut refusals = Vec::new();
        for user in [ALICE, HIDDEN, NOBODY] {
            let request = IsUserInTenantRequest::new(HOME, user);
            let answer = backend.is_user_in_tenant(viewer.context(), request).await;
            refusals.push(refusal(answer, scenario));
        }
        assert_same(&refusals, scenario);
    }
}
