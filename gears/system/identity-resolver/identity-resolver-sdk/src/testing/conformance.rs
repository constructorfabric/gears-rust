//! The suite that every plugin of the identity resolver passes.
//!
//! [`run`] takes a builder that turns a list of groups into a backend that holds
//! exactly those groups: the storage of the plugin, seeded from the list. It
//! panics with the name of the scenario that fails.
//!
//! It also takes the [`Source`]: how the source of the plugin marks groups as ones for
//! roles, and whether one can see that the deletion of a group runs. Not every source has
//! them. Without a mark `role_assignable` must be `false` for each group. Without a visible
//! deletion no group is `deleting`.
//!
//! ```ignore
//! #[tokio::test]
//! async fn conformance() {
//!     let source = Source::new().with_role_mark().with_visible_deletion();
//!     identity_resolver_sdk::testing::conformance::run(source, |groups| async move {
//!         Arc::new(my_plugin_with(groups)) as Arc<dyn IdentityResolverPluginBackend>
//!     })
//!     .await;
//! }
//! ```
//!
//! The suite cannot see some rules that a plugin must keep as well: a change is
//! visible at the next call, a source that fails is an error and not an empty
//! set, no two groups of the source have one id, and a group is not in the answer
//! only because it is the parent of another one. A plugin tests them on its own
//! storage.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;

use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{PlatformIdentity, PlatformSecurityContext};
use uuid::Uuid;

use super::TestGroup;
use crate::contract::IdentityResolverPluginBackend;
use crate::ids::{TenantId, UserGroupId, UserId, UserRef};
use crate::models::{
    GetDirectGroupIdsRequest, GetGroupStateRequest, MAX_DIRECT_GROUPS, UserGroupState,
};

const HOME: TenantId = TenantId(id(0x1, 1));
const OTHER: TenantId = TenantId(id(0x1, 2));
const NO_TENANT: TenantId = TenantId(id(0x1, 3));

const ALICE: UserId = UserId(id(0x2, 1));
const BOB: UserId = UserId(id(0x2, 2));
const LONER: UserId = UserId(id(0x2, 3));
const NOBODY: UserId = UserId(id(0x2, 4));

const STAFF: UserGroupId = UserGroupId(id(0x3, 1));
const ADMINS: UserGroupId = UserGroupId(id(0x3, 2));
/// Has the mark for roles, and its deletion has begun.
const LEAVING: UserGroupId = UserGroupId(id(0x3, 3));
/// Has no members and no mark of its own.
const EMPTY: UserGroupId = UserGroupId(id(0x3, 4));
/// A group of [`OTHER`]. The user with the id of [`ALICE`] there is a member.
const ABROAD: UserGroupId = UserGroupId(id(0x3, 5));
const NO_GROUP: UserGroupId = UserGroupId(id(0x3, 6));
/// Has no mark of its own, and its deletion has begun.
const GOING: UserGroupId = UserGroupId(id(0x3, 7));

/// A fixed UUID of version 4 for the thing `n` of the kind `kind`.
const fn id(kind: u16, n: u64) -> Uuid {
    Uuid::from_fields(0x00c0_4f04, kind, 0x4000, &{
        let mut tail = n.to_be_bytes();
        tail[0] = 0x80;
        tail
    })
}

/// How the source of a plugin marks groups as ones for roles.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum RoleMark {
    /// Not at all. `role_assignable` must be `false` for each group.
    #[default]
    None,
    /// Each group on its own. The suite has groups with the mark and groups without it.
    PerGroup,
    /// All groups at once, for example by one setting. `role_assignable` must be `true` for
    /// each group that is there.
    EveryGroup,
}

/// What the source of a plugin has.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Source {
    /// How it marks groups as ones for roles.
    pub role_mark: RoleMark,
    /// Whether a group whose deletion has begun can be seen. Without it the suite has no
    /// such group, and no group must be `deleting`.
    pub visible_deletion: bool,
}

impl Source {
    /// A source that has neither of the two.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            role_mark: RoleMark::None,
            visible_deletion: false,
        }
    }

    /// The source marks each group on its own as one for roles.
    #[must_use]
    pub const fn with_role_mark(mut self) -> Self {
        self.role_mark = RoleMark::PerGroup;
        self
    }

    /// The source marks all its groups at once as ones for roles.
    #[must_use]
    pub const fn with_role_mark_for_every_group(mut self) -> Self {
        self.role_mark = RoleMark::EveryGroup;
        self
    }

    /// The deletion of a group can be seen while it runs.
    #[must_use]
    pub const fn with_visible_deletion(mut self) -> Self {
        self.visible_deletion = true;
        self
    }
}

fn groups(source: Source) -> Vec<TestGroup> {
    let marked = |group: TestGroup| match source.role_mark {
        RoleMark::None => group,
        RoleMark::PerGroup | RoleMark::EveryGroup => group.role_assignable(),
    };
    let unmarked = |group: TestGroup| match source.role_mark {
        RoleMark::None | RoleMark::PerGroup => group,
        RoleMark::EveryGroup => group.role_assignable(),
    };
    let mut groups = vec![
        marked(TestGroup::new(HOME, STAFF, [ALICE, BOB])),
        marked(TestGroup::new(HOME, ADMINS, [ALICE])),
        unmarked(TestGroup::new(HOME, EMPTY, [])),
        marked(TestGroup::new(OTHER, ABROAD, [ALICE])),
    ];
    if source.visible_deletion {
        groups.push(marked(TestGroup::new(HOME, LEAVING, [ALICE])).deleting());
        groups.push(unmarked(TestGroup::new(HOME, GOING, [BOB])).deleting());
    }
    groups
}

/// `count` groups of [`HOME`], each with [`ALICE`] as a member.
fn many_groups(count: usize) -> Vec<TestGroup> {
    let numbers = (0_u64..).take(count);
    numbers
        .map(|n| TestGroup::new(HOME, UserGroupId(id(0x4, n)), [ALICE]))
        .collect()
}

fn contexts() -> [PlatformSecurityContext; 2] {
    [
        PlatformSecurityContext::outbound_marker(),
        PlatformSecurityContext::new(PlatformIdentity::Shared {
            name: "some-workload".to_owned(),
        }),
    ]
}

fn caller(ctx: &PlatformSecurityContext) -> &'static str {
    if ctx.is_outbound_marker() {
        "a gear in the same process"
    } else {
        "a workload"
    }
}

/// The groups of a user for the caller `ctx`, each one once.
async fn groups_for(
    ctx: PlatformSecurityContext,
    backend: &dyn IdentityResolverPluginBackend,
    user: UserRef,
) -> Result<BTreeSet<UserGroupId>, CanonicalError> {
    let request = GetDirectGroupIdsRequest::new(user);
    let ids = backend.get_direct_group_ids(ctx, request).await?.group_ids;
    assert!(
        ids.iter().all(|id| !id.0.is_nil()),
        "a nil id is in the answer"
    );
    let count = ids.len();
    let set: BTreeSet<_> = ids.into_iter().collect();
    assert_eq!(set.len(), count, "a group is in the answer more than once");
    Ok(set)
}

/// The groups of a user, the same for every caller.
async fn direct_groups(
    backend: &dyn IdentityResolverPluginBackend,
    tenant_id: TenantId,
    user_id: UserId,
) -> Result<BTreeSet<UserGroupId>, CanonicalError> {
    let user = UserRef::new(tenant_id, user_id);
    let [local, remote] = contexts();
    let for_local = groups_for(local, backend, user).await?;
    let for_remote = groups_for(remote, backend, user).await?;
    assert!(
        for_local == for_remote,
        "the groups of a user depend on the caller"
    );
    Ok(for_local)
}

/// Runs the whole suite against the backends of `build`, whose source has what `source`
/// says.
///
/// # Panics
///
/// When a backend answers a scenario differently from the contract.
pub async fn run<F, Fut>(source: Source, build: F)
where
    F: Fn(Vec<TestGroup>) -> Fut,
    Fut: Future<Output = Arc<dyn IdentityResolverPluginBackend>>,
{
    let backend = build(groups(source)).await;
    users(backend.as_ref(), source).await;
    one_tenant_for_each_group(backend.as_ref()).await;
    states(backend.as_ref(), source).await;

    let nothing = build(Vec::new()).await;
    assert_groups(
        nothing.as_ref(),
        HOME,
        ALICE,
        &[],
        "a provider without groups",
    )
    .await;

    let full = build(many_groups(MAX_DIRECT_GROUPS)).await;
    let set = direct_groups(full.as_ref(), HOME, ALICE)
        .await
        .unwrap_or_else(|err| panic!("a user with the maximum of groups: {err:?}"));
    let expected = many_groups(MAX_DIRECT_GROUPS);
    let expected: BTreeSet<_> = expected.iter().map(|group| group.group_id).collect();
    assert!(
        set == expected,
        "a user with the maximum of groups: {} of {} groups",
        set.len(),
        expected.len()
    );

    // Each caller on its own: the error for one says nothing about the other.
    let too_many = build(many_groups(MAX_DIRECT_GROUPS + 1)).await;
    for ctx in contexts() {
        let caller = caller(&ctx);
        let user = UserRef::new(HOME, ALICE);
        match groups_for(ctx, too_many.as_ref(), user).await {
            Err(CanonicalError::Internal { .. }) => {}
            Ok(set) => panic!(
                "a user with more groups than the maximum is an error for {caller}, and not {} \
                 groups",
                set.len()
            ),
            // The request is right, and to wait does not help.
            Err(err) => panic!(
                "a user with more groups than the maximum is `Internal` for {caller}, and not \
                 {err:?}"
            ),
        }
    }
}

async fn assert_groups(
    backend: &dyn IdentityResolverPluginBackend,
    tenant_id: TenantId,
    user_id: UserId,
    expected: &[UserGroupId],
    scenario: &str,
) {
    let set = direct_groups(backend, tenant_id, user_id)
        .await
        .unwrap_or_else(|err| panic!("{scenario}: {err:?}"));
    let expected: BTreeSet<_> = expected.iter().copied().collect();
    assert_eq!(set, expected, "{scenario}");
}

async fn users(backend: &dyn IdentityResolverPluginBackend, source: Source) {
    // The last group of each has begun its deletion. Without `visible_deletion` it is not
    // there.
    let seen = |groups: &'static [UserGroupId]| {
        let hidden = usize::from(!source.visible_deletion);
        &groups[..groups.len() - hidden]
    };
    for (tenant_id, user_id, expected, scenario) in [
        (
            HOME,
            ALICE,
            seen(&[STAFF, ADMINS, LEAVING]),
            "all groups of a user, also one whose deletion has begun",
        ),
        (
            HOME,
            BOB,
            seen(&[STAFF, GOING]),
            "only the groups of this user",
        ),
        (HOME, LONER, &[], "a user without groups"),
        (HOME, NOBODY, &[], "a user that the provider does not know"),
        (
            OTHER,
            ALICE,
            &[ABROAD],
            "the same user id in another tenant is another user",
        ),
        (OTHER, BOB, &[], "a user of another tenant"),
        (
            NO_TENANT,
            ALICE,
            &[],
            "a tenant that the provider does not know",
        ),
    ] {
        assert_groups(backend, tenant_id, user_id, expected, scenario).await;
    }
}

/// The id of a group names one group in the whole deployment. So only users of one
/// tenant are members of it, and it is absent in every other tenant.
async fn one_tenant_for_each_group(backend: &dyn IdentityResolverPluginBackend) {
    for group_id in [STAFF, ADMINS, LEAVING, GOING, EMPTY, ABROAD, NO_GROUP] {
        let mut tenants = BTreeSet::new();
        for tenant_id in [HOME, OTHER, NO_TENANT] {
            let mut known = false;
            for ctx in contexts() {
                let request = GetGroupStateRequest::new(tenant_id, group_id);
                let answer = backend.get_group_state(ctx.clone(), request).await;
                known |= answer.is_ok_and(|answer| answer.state != UserGroupState::Absent);
                for user_id in [ALICE, BOB, LONER, NOBODY] {
                    let user = UserRef::new(tenant_id, user_id);
                    let groups = groups_for(ctx.clone(), backend, user).await;
                    known |= groups.is_ok_and(|groups| groups.contains(&group_id));
                }
            }
            if known {
                tenants.insert(tenant_id.0);
            }
        }
        assert!(
            tenants.len() <= 1,
            "{group_id:?} is a group of more than one tenant"
        );
    }
}

/// The state and `role_assignable` do not depend on each other, but a group that is not
/// there has no mark.
async fn states(backend: &dyn IdentityResolverPluginBackend, source: Source) {
    use UserGroupState::{Absent, Active, Deleting};
    for (tenant_id, group_id, state, marked, scenario) in [
        (HOME, STAFF, Active, true, "a group with the mark for roles"),
        (
            HOME,
            EMPTY,
            Active,
            false,
            "a group without a mark of its own",
        ),
        (
            HOME,
            LEAVING,
            Deleting,
            true,
            "a group with the mark whose deletion has begun",
        ),
        (
            HOME,
            GOING,
            Deleting,
            false,
            "a group without a mark of its own whose deletion has begun",
        ),
        (
            HOME,
            NO_GROUP,
            Absent,
            false,
            "a group that the provider does not know",
        ),
        (HOME, ABROAD, Absent, false, "a group of another tenant"),
        (OTHER, ABROAD, Active, true, "that group in its own tenant"),
        (
            NO_TENANT,
            STAFF,
            Absent,
            false,
            "a tenant that the provider does not know",
        ),
    ] {
        if state == Deleting && !source.visible_deletion {
            continue;
        }
        let role_assignable = match source.role_mark {
            RoleMark::None => false,
            RoleMark::PerGroup => marked,
            RoleMark::EveryGroup => state != Absent,
        };
        for ctx in contexts() {
            let request = GetGroupStateRequest::new(tenant_id, group_id);
            let answer = backend
                .get_group_state(ctx, request)
                .await
                .unwrap_or_else(|err| panic!("{scenario}: {err:?}"));
            assert_eq!(answer.state, state, "{scenario}: the state");
            assert_eq!(
                answer.role_assignable, role_assignable,
                "{scenario}: `role_assignable`"
            );
        }
    }
}
