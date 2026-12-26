//! The mock has the real semantics, and the suite finds the mistakes that it is
//! there for.

use std::sync::Arc;

use uuid::Uuid;

use super::conformance::Source;
use super::*;
use crate::ids::UserRef;

const TENANT: TenantId = TenantId(Uuid::from_u128(0x7e4a));
const USER: UserId = UserId(Uuid::from_u128(0x000a_11ce));
const GROUP: UserGroupId = UserGroupId(Uuid::from_u128(0x6e0));

const EVERYTHING: Source = Source::new().with_role_mark().with_visible_deletion();

type Backend = Arc<dyn IdentityResolverPluginBackend>;
type Build = fn(Vec<TestGroup>) -> Backend;

fn ctx() -> PlatformSecurityContext {
    PlatformSecurityContext::outbound_marker()
}

fn direct() -> GetDirectGroupIdsRequest {
    GetDirectGroupIdsRequest::new(UserRef::new(TENANT, USER))
}

fn group_state() -> GetGroupStateRequest {
    GetGroupStateRequest::new(TENANT, GROUP)
}

#[tokio::test]
async fn the_mock_passes_the_suite_for_every_source() {
    let (none, full) = (Source::new(), EVERYTHING);
    let sources = [
        none,
        none.with_role_mark(),
        none.with_role_mark_for_every_group(),
        none.with_visible_deletion(),
        full,
        none.with_role_mark_for_every_group()
            .with_visible_deletion(),
    ];
    for source in sources {
        conformance::run(source, |groups| async {
            Arc::new(MockIdentityResolver::new(groups)) as Backend
        })
        .await;
    }
}

#[tokio::test]
async fn the_mock_answers_from_its_current_groups_and_records_the_calls() {
    let group = TestGroup::new(TENANT, GROUP, [USER]).role_assignable();
    let mock = MockIdentityResolver::new([group.clone()]);
    let api: &dyn IdentityResolverApi = &mock;

    let answer = api.get_direct_group_ids(ctx(), direct()).await.unwrap();
    assert_eq!(answer.group_ids, [GROUP]);
    mock.set_groups([group.deleting()]);
    let answer = api.get_direct_group_ids(ctx(), direct()).await.unwrap();
    assert_eq!(answer.group_ids, [GROUP], "until the group is gone");
    let answer = api.get_group_state(ctx(), group_state()).await.unwrap();
    let deleting = GetGroupStateResponse::new(UserGroupState::Deleting, true);
    assert_eq!(answer, deleting);
    mock.set_groups([]);
    let answer = api.get_direct_group_ids(ctx(), direct()).await.unwrap();
    assert!(answer.group_ids.is_empty());
    let answer = api.get_group_state(ctx(), group_state()).await.unwrap();
    let absent = GetGroupStateResponse::new(UserGroupState::Absent, false);
    assert_eq!(answer, absent);

    assert_eq!(mock.direct_group_calls(), vec![direct(); 3]);
    assert_eq!(mock.group_state_calls(), vec![group_state(); 2]);
    assert_eq!(mock.call_count(), 5);
    assert_eq!(
        format!("{mock:?}"),
        "MockIdentityResolver { groups: 0, direct_group_calls: 3, group_state_calls: 2 }"
    );
}

#[tokio::test]
async fn the_mock_fails_both_operations() {
    let mock = MockIdentityResolver::new([]);
    mock.fail_with(CanonicalError::service_unavailable().create());
    let api: &dyn IdentityResolverApi = &mock;

    let groups = api.get_direct_group_ids(ctx(), direct()).await;
    let state = api.get_group_state(ctx(), group_state()).await;

    assert!(matches!(
        groups,
        Err(CanonicalError::ServiceUnavailable { .. })
    ));
    assert!(matches!(
        state,
        Err(CanonicalError::ServiceUnavailable { .. })
    ));
}

/// An anonymous identity has nil ids. A consumer sees it in its own tests.
#[tokio::test]
async fn the_mock_refuses_a_nil_id_as_the_resolver_does() {
    let mock = MockIdentityResolver::new([]);
    mock.direct_groups_returns(Ok(GetDirectGroupIdsResponse::new(vec![GROUP])));
    let api: &dyn IdentityResolverApi = &mock;
    let nobody = UserRef::new(TENANT, UserId(Uuid::nil()));
    let nothing = GetGroupStateRequest::new(TenantId(Uuid::nil()), GROUP);

    let groups = api.get_direct_group_ids(ctx(), GetDirectGroupIdsRequest::new(nobody));
    let state = api.get_group_state(ctx(), nothing);

    assert!(matches!(
        groups.await,
        Err(CanonicalError::InvalidArgument { .. })
    ));
    assert!(matches!(
        state.await,
        Err(CanonicalError::InvalidArgument { .. })
    ));
}

#[toolkit_canonical_errors::resource_error(toolkit_gts::gts_id!("cf.test.identity.provider.v1~"))]
struct Provider;

/// A mistake that a plugin can make.
#[derive(Clone, Copy)]
enum Mistake {
    CutsAtTheMaximum,
    CutsAtTheMaximumForAWorkload,
    BlamesTheRequestForTooManyGroups,
    IgnoresTheTenant,
    LeavesOutADeletingGroup,
    RepeatsAGroup,
    GivesANilGroup,
    AsksWhoCalls,
    AsksWhoCallsForTheState,
    ADeletingGroupIsActive,
    ADeletingGroupIsAbsent,
    ADeletingGroupIsNotRoleAssignable,
    EveryGroupIsRoleAssignable,
    AnAbsentGroupIsRoleAssignable,
    AnUnknownGroupIsNotFound,
    GivesAGroupToEveryTenant,
}

/// Runs the suite for `source` with the plugins of `build`, and gives the message of the
/// scenario that fails.
async fn failure(source: Source, build: Build) -> Option<String> {
    let suite = tokio::spawn(conformance::run(source, move |groups| async move {
        build(groups)
    }));
    message_of(suite).await
}

async fn message_of(suite: tokio::task::JoinHandle<()>) -> Option<String> {
    let panic = suite.await.err()?.into_panic();
    let text = panic.downcast_ref::<String>().cloned();
    let text = text.or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()));
    Some(text.unwrap_or_default())
}

/// A source without a mark, with one mark for all its groups, or one that deletes a group
/// at once, is no mistake. A plugin says so, and the suite holds it to that.
#[tokio::test]
async fn a_plugin_says_what_its_source_has() {
    let complete = |groups| Arc::new(MockIdentityResolver::new(groups)) as Backend;
    let without_mark = |mut groups: Vec<TestGroup>| {
        for group in &mut groups {
            group.role_assignable = false;
        }
        Arc::new(MockIdentityResolver::new(groups)) as Backend
    };
    let deletes_at_once = |mut groups: Vec<TestGroup>| {
        groups.retain(|group| !group.deleting);
        Arc::new(MockIdentityResolver::new(groups)) as Backend
    };
    // One setting marks all groups, whatever the suite says about each of them. Without a
    // mark this is no free choice of a value.
    let always_true = |mut groups: Vec<TestGroup>| {
        for group in &mut groups {
            group.role_assignable = true;
        }
        Arc::new(MockIdentityResolver::new(groups)) as Backend
    };
    let one_unmarked = |mut groups: Vec<TestGroup>| {
        let empty = groups.iter_mut().find(|group| group.members.is_empty());
        empty.unwrap().role_assignable = false;
        Arc::new(MockIdentityResolver::new(groups)) as Backend
    };
    let none = Source::new();
    let (mark, deletion) = (none.with_role_mark(), none.with_visible_deletion());
    let every = none.with_role_mark_for_every_group();
    let wrong_mark = Some("with the mark for roles: `role_assignable`");
    let not_every_mark = Some("without a mark of its own: `role_assignable`");
    let cases: [(Source, Build, Option<&str>); 15] = [
        (EVERYTHING, complete, None),
        (none, without_mark, None),
        (deletion, without_mark, None),
        (mark, without_mark, wrong_mark),
        (none, always_true, wrong_mark),
        (deletion, always_true, wrong_mark),
        (every, always_true, None),
        (every.with_visible_deletion(), always_true, None),
        (every, deletes_at_once, None),
        (every, without_mark, wrong_mark),
        (every, one_unmarked, not_every_mark),
        (mark, always_true, not_every_mark),
        (none, deletes_at_once, None),
        (mark, deletes_at_once, None),
        (
            deletion,
            deletes_at_once,
            Some("also one whose deletion has begun"),
        ),
    ];
    for (number, (source, build, expected)) in cases.into_iter().enumerate() {
        match (failure(source, build).await, expected) {
            (None, None) => {}
            (Some(text), Some(expected)) => {
                assert!(text.contains(expected), "case {number}: {text}");
            }
            (text, expected) => panic!("case {number}: {text:?}, and not {expected:?}"),
        }
    }
}

struct Broken {
    groups: Vec<TestGroup>,
    mistake: Mistake,
}

#[async_trait]
impl IdentityResolverPluginBackend for Broken {
    async fn get_direct_group_ids(
        &self,
        ctx: PlatformSecurityContext,
        req: GetDirectGroupIdsRequest,
    ) -> Result<GetDirectGroupIdsResponse, CanonicalError> {
        let groups = self.groups.iter().filter(|group| match self.mistake {
            Mistake::IgnoresTheTenant => true,
            Mistake::LeavesOutADeletingGroup => {
                !group.deleting && group.tenant_id == req.user.tenant_id
            }
            _ => group.tenant_id == req.user.tenant_id,
        });
        let groups = groups.filter(|group| group.members.contains(&req.user.user_id));
        let mut ids: Vec<_> = groups.map(|group| group.group_id).collect();
        match self.mistake {
            Mistake::CutsAtTheMaximum => ids.truncate(MAX_DIRECT_GROUPS),
            Mistake::CutsAtTheMaximumForAWorkload if ids.len() > MAX_DIRECT_GROUPS => {
                if ctx.is_outbound_marker() {
                    return Err(CanonicalError::internal("too many groups").create());
                }
                ids.truncate(MAX_DIRECT_GROUPS);
            }
            Mistake::BlamesTheRequestForTooManyGroups if ids.len() > MAX_DIRECT_GROUPS => {
                return Err(Provider::invalid_argument()
                    .with_field_violation("user", "has too many groups", "TOO_MANY")
                    .create());
            }
            Mistake::RepeatsAGroup => ids.extend_from_within(..),
            Mistake::GivesANilGroup => ids.push(UserGroupId(Uuid::nil())),
            Mistake::AsksWhoCalls if !ctx.is_outbound_marker() => ids.clear(),
            _ => {}
        }
        Ok(GetDirectGroupIdsResponse::new(ids))
    }

    async fn get_group_state(
        &self,
        ctx: PlatformSecurityContext,
        req: GetGroupStateRequest,
    ) -> Result<GetGroupStateResponse, CanonicalError> {
        let everywhere = matches!(self.mistake, Mistake::GivesAGroupToEveryTenant);
        let mut groups = self.groups.iter();
        let group = groups.find(|group| {
            group.group_id == req.group_id && (everywhere || group.tenant_id == req.tenant_id)
        });
        let answer = match group {
            None if matches!(self.mistake, Mistake::AnUnknownGroupIsNotFound) => {
                return Err(Provider::not_found("no such group")
                    .with_resource("group")
                    .create());
            }
            None => GetGroupStateResponse::new(UserGroupState::Absent, false),
            Some(group) if group.deleting => {
                GetGroupStateResponse::new(UserGroupState::Deleting, group.role_assignable)
            }
            Some(group) => {
                GetGroupStateResponse::new(UserGroupState::Active, group.role_assignable)
            }
        };
        let GetGroupStateResponse {
            state,
            role_assignable,
        } = answer;
        Ok(match (self.mistake, state) {
            (Mistake::AsksWhoCallsForTheState, _) if !ctx.is_outbound_marker() => {
                GetGroupStateResponse::new(UserGroupState::Absent, false)
            }
            (Mistake::ADeletingGroupIsActive, UserGroupState::Deleting) => {
                GetGroupStateResponse::new(UserGroupState::Active, role_assignable)
            }
            (Mistake::ADeletingGroupIsAbsent, UserGroupState::Deleting) => {
                GetGroupStateResponse::new(UserGroupState::Absent, false)
            }
            (Mistake::ADeletingGroupIsNotRoleAssignable, UserGroupState::Deleting) => {
                GetGroupStateResponse::new(state, false)
            }
            (Mistake::EveryGroupIsRoleAssignable, UserGroupState::Active)
            | (Mistake::AnAbsentGroupIsRoleAssignable, UserGroupState::Absent) => {
                GetGroupStateResponse::new(state, true)
            }
            _ => answer,
        })
    }
}

#[tokio::test]
async fn the_suite_finds_every_mistake() {
    for (mistake, message) in [
        (
            Mistake::CutsAtTheMaximum,
            "more groups than the maximum is an error for a gear in the same process",
        ),
        (
            Mistake::CutsAtTheMaximumForAWorkload,
            "more groups than the maximum is an error for a workload",
        ),
        (
            Mistake::BlamesTheRequestForTooManyGroups,
            "more groups than the maximum is `Internal` for a gear in the same process",
        ),
        (Mistake::IgnoresTheTenant, "all groups of a user"),
        (
            Mistake::LeavesOutADeletingGroup,
            "all groups of a user, also one whose deletion has begun",
        ),
        (Mistake::RepeatsAGroup, "more than once"),
        (Mistake::GivesANilGroup, "a nil id is in the answer"),
        (Mistake::AsksWhoCalls, "depend on the caller"),
        (
            Mistake::AsksWhoCallsForTheState,
            "a group with the mark for roles: the state",
        ),
        (
            Mistake::ADeletingGroupIsActive,
            "whose deletion has begun: the state",
        ),
        (
            Mistake::ADeletingGroupIsAbsent,
            "whose deletion has begun: the state",
        ),
        (
            Mistake::ADeletingGroupIsNotRoleAssignable,
            "whose deletion has begun: `role_assignable`",
        ),
        (
            Mistake::EveryGroupIsRoleAssignable,
            "a group without a mark of its own: `role_assignable`",
        ),
        (
            Mistake::AnAbsentGroupIsRoleAssignable,
            "a group that the provider does not know: `role_assignable`",
        ),
        (
            Mistake::AnUnknownGroupIsNotFound,
            "a group that the provider does not know",
        ),
        (
            Mistake::GivesAGroupToEveryTenant,
            "a group of more than one tenant",
        ),
    ] {
        let suite = tokio::spawn(conformance::run(EVERYTHING, move |groups| async move {
            Arc::new(Broken { groups, mistake }) as Backend
        }));
        let text = message_of(suite).await.expect(message);
        assert!(text.contains(message), "{message}: {text}");
    }
}
