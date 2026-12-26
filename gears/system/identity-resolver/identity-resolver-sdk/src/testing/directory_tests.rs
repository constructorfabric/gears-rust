//! The mock has the real semantics, and the suite finds the mistakes that it is
//! there for.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex};

use super::super::directory_conformance;
use super::*;
use crate::directory::IdentityDirectoryApiExt;
use crate::ids::{UserGroupId, UserId, UserRef};

const TENANT: TenantId = TenantId(Uuid::from_u128(0x7e4a));
const USER: UserId = UserId(Uuid::from_u128(0x000a_11ce));
const COLLEAGUE: UserId = UserId(Uuid::from_u128(0x000b_0b00));
const GROUP: UserGroupId = UserGroupId(Uuid::from_u128(0x6e0));
const SECOND_GROUP: UserGroupId = UserGroupId(Uuid::from_u128(0x6e1));
const VIEWER: TestViewer = TestViewer::new(Uuid::from_u128(0x51ee), TENANT).with_verification();

type Backend = Arc<dyn IdentityDirectoryPluginBackend>;

fn holds() -> TestDirectory {
    let user = |id| UserInfo::new(id, TENANT).with_username("a-name");
    let group = |id| GroupInfo::new(id, TENANT, "a-group-name");
    TestDirectory::new()
        .with_users([user(USER), user(COLLEAGUE)])
        .with_groups([group(GROUP), group(SECOND_GROUP)])
        .with_viewers([VIEWER])
}

fn users() -> GetUsersRequest {
    GetUsersRequest::new(TENANT, [USER])
}

fn groups() -> GetGroupsRequest {
    GetGroupsRequest::new(TENANT, [GROUP])
}

fn in_tenant() -> IsUserInTenantRequest {
    IsUserInTenantRequest::new(UserRef::new(TENANT, USER))
}

fn unavailable() -> CanonicalError {
    CanonicalError::service_unavailable().create()
}

#[tokio::test]
async fn the_mock_passes_the_suite() {
    directory_conformance::run(|directory| async {
        Arc::new(MockIdentityDirectory::new(directory)) as Backend
    })
    .await;
}

/// One permission for all users of a tenant is no mistake. A plugin says so, and the suite
/// holds it to that. The groups stay as strict as before.
#[tokio::test]
async fn a_plugin_says_that_it_hides_no_single_user() {
    let suite = |mistake: Option<Mistake>| async move {
        let suite = directory_conformance::run_without_hidden_users(move |directory| async move {
            match mistake {
                None => Arc::new(MockIdentityDirectory::new(directory)) as Backend,
                Some(mistake) => Arc::new(Broken::new(directory, mistake)) as Backend,
            }
        });
        let failure = tokio::spawn(suite).await.err()?.into_panic();
        Some(message(failure.as_ref()))
    };
    for mistake in [None, Some(Mistake::ShowsHiddenUsers)] {
        assert_eq!(suite(mistake).await, None);
    }
    for (mistake, expected) in [
        (
            Mistake::HidesAUserWhomAllMaySee,
            "a user whom every viewer may see",
        ),
        (Mistake::ShowsHiddenGroups, "a hidden group"),
        (
            Mistake::DecidesAboutGroupsByTheTenantOnly,
            "a viewer who may see what another viewer of the tenant may not: other groups",
        ),
        (Mistake::IgnoresTheTenant, "a user with every name"),
        (
            Mistake::VerifiesForEveryViewer,
            "a verification without the permission of its own",
        ),
    ] {
        let text = suite(Some(mistake)).await.expect(expected);
        assert!(text.contains(expected), "{expected}: {text}");
    }
}

#[tokio::test]
async fn the_mock_answers_from_what_it_holds_and_records_the_calls() {
    let mock = MockIdentityDirectory::new(holds());
    let api: &dyn IdentityDirectoryApi = &mock;
    let ctx = || VIEWER.context();

    assert_eq!(api.get_users(ctx(), users()).await.unwrap().users.len(), 1);
    let found = api.get_groups(ctx(), groups()).await.unwrap();
    assert_eq!(found.groups[0].name, "a-group-name");
    let answer = api.is_user_in_tenant(ctx(), in_tenant()).await.unwrap();
    assert!(answer.in_tenant);
    mock.set(TestDirectory::default());
    assert!(
        api.get_users(ctx(), users())
            .await
            .unwrap()
            .users
            .is_empty()
    );

    assert_eq!(mock.user_calls(), [users(), users()]);
    assert_eq!(mock.group_calls(), [groups()]);
    assert_eq!(mock.in_tenant_calls(), [in_tenant()]);
    assert_eq!(mock.call_count(), 4);
    let viewers = mock.viewers();
    assert!(viewers.iter().all(|c| c.subject_id() == VIEWER.subject_id));
    assert_eq!(
        format!("{mock:?}"),
        "MockIdentityDirectory { users: 0, groups: 0, calls: 4 }"
    );
}

#[tokio::test]
async fn the_mock_fails_all_operations() {
    let mock = MockIdentityDirectory::new(holds());
    mock.fail_with(unavailable());
    let api: &dyn IdentityDirectoryApi = &mock;
    let ctx = || VIEWER.context();

    let errors = [
        api.get_users(ctx(), users()).await.map(drop),
        api.get_groups(ctx(), groups()).await.map(drop),
        api.is_user_in_tenant(ctx(), in_tenant()).await.map(drop),
    ];

    for error in errors {
        assert!(matches!(
            error,
            Err(CanonicalError::ServiceUnavailable { .. })
        ));
    }
}

/// A consumer must see in its own tests that it has no viewer, or no ids.
#[tokio::test]
async fn the_mock_refuses_what_the_resolver_refuses() {
    let mock = MockIdentityDirectory::new(holds());
    let api: &dyn IdentityDirectoryApi = &mock;

    let nobody = api.get_users(SecurityContext::anonymous(), users()).await;
    let nothing = GetUsersRequest::new(TENANT, []);
    let nothing = api.get_users(VIEWER.context(), nothing).await;

    assert!(matches!(
        nobody,
        Err(CanonicalError::Unauthenticated { .. })
    ));
    assert!(matches!(
        nothing,
        Err(CanonicalError::InvalidArgument { .. })
    ));
}

/// The colleague and the second group cannot be read.
fn source() -> directory_conformance::FailingSource {
    let (users, groups) = ([USER, COLLEAGUE], [GROUP, SECOND_GROUP]);
    directory_conformance::FailingSource::new(VIEWER.context(), TENANT, users, groups)
}

fn break_the_source(mock: &MockIdentityDirectory) {
    mock.fail_for(COLLEAGUE.0, unavailable());
    mock.fail_for(SECOND_GROUP.0, unavailable());
}

#[tokio::test]
async fn a_failed_part_of_the_mock_fails_the_call() {
    let mock = MockIdentityDirectory::new(holds());
    break_the_source(&mock);

    directory_conformance::failing_source(&mock, &source()).await;

    // Also through the lookups of one record: this is no `NotFound`.
    let api: &dyn IdentityDirectoryApi = &mock;
    let user = UserRef::new(TENANT, COLLEAGUE);
    let err = api.get_user(VIEWER.context(), user).await;
    assert!(matches!(
        err,
        Err(CanonicalError::ServiceUnavailable { .. })
    ));
}

/// The viewer decides, and not only their tenant.
#[tokio::test]
async fn the_mock_hides_a_record_from_one_viewer_only() {
    let another = TestViewer::new(Uuid::from_u128(0x51ef), TENANT);
    let user = TestUser::new(UserInfo::new(USER, TENANT)).hidden_from([&another]);
    let group = GroupInfo::new(GROUP, TENANT, "a-group-name");
    let group = TestGroupInfo::new(group).hidden_from([&another]);
    let holds = TestDirectory::new().with_users([user]).with_groups([group]);
    let mock = MockIdentityDirectory::new(holds);
    let api: &dyn IdentityDirectoryApi = &mock;

    for (viewer, expected) in [(VIEWER, 1), (another, 0), (VIEWER, 1)] {
        let found = api.get_users(viewer.context(), users()).await.unwrap();
        assert_eq!(found.users.len(), expected);
        let found = api.get_groups(viewer.context(), groups()).await.unwrap();
        assert_eq!(found.groups.len(), expected);
    }
}

/// A mistake that a plugin can make.
#[derive(Clone, Copy, PartialEq)]
enum Mistake {
    DecidesAboutUsersByTheTenantOnly,
    DecidesAboutGroupsByTheTenantOnly,
    CachesUsersWithoutTheViewer,
    CachesGroupsWithoutTheViewer,
    CachesFoundUsersWithoutTheViewer,
    CachesFoundGroupsWithoutTheViewer,
    AnUnknownTenantHasNoUsers,
    AnUnknownTenantHasNoGroups,
    NobodyIsInAnUnknownTenant,
    ShowsHiddenUsers,
    ShowsHiddenGroups,
    HidesAUserWhomAllMaySee,
    ReportsAHiddenUser,
    IgnoresTheTenant,
    RepeatsAUser,
    AddsAUser,
    CutsTheBatch,
    MakesUpADisplayName,
    LetsEveryTenantLookUp,
    LetsEveryTenantLookUpGroups,
    EmptyForAStranger,
    VerifiesForEveryViewer,
    LooksUpBeforeThePermission,
    AHiddenUserIsNotInTheTenant,
    SkipsAFailedUser,
    SkipsAFailedGroup,
    AFailedVerificationIsFalse,
}

/// What was found for a tenant and an id, whoever asked.
type Cache<Id, Info> = Mutex<HashMap<(TenantId, Id), Option<Info>>>;

/// The records `ids` from `cache`. One that is not in it comes from `read`. Without
/// `keeps_missing` the cache keeps only what was found.
fn cached<Id: Copy + Eq + Hash, Info: Clone>(
    cache: &Cache<Id, Info>,
    keeps_missing: bool,
    tenant_id: TenantId,
    ids: Vec<Id>,
    read: impl Fn(Id) -> Option<Info>,
) -> Vec<Info> {
    let mut cache = cache.lock().unwrap();
    let records = ids.into_iter().filter_map(|id| {
        let known = cache.get(&(tenant_id, id)).cloned();
        let known = known.unwrap_or_else(|| read(id));
        if known.is_some() || keeps_missing {
            cache.insert((tenant_id, id), known.clone());
        }
        known
    });
    records.collect()
}

/// The mock with one mistake on top.
struct Broken {
    inner: MockIdentityDirectory,
    holds: TestDirectory,
    mistake: Mistake,
    users: Cache<UserId, UserInfo>,
    groups: Cache<UserGroupId, GroupInfo>,
}

impl Broken {
    fn new(holds: TestDirectory, mistake: Mistake) -> Self {
        let mut seen = holds.clone();
        match mistake {
            Mistake::ShowsHiddenUsers => {
                seen.users.iter_mut().for_each(|u| u.hidden_from.clear());
            }
            Mistake::ShowsHiddenGroups => {
                seen.groups.iter_mut().for_each(|g| g.hidden_from.clear());
            }
            Mistake::HidesAUserWhomAllMaySee => {
                let all: Vec<_> = seen.viewers.iter().map(|v| v.subject_id).collect();
                let mut visible = seen.users.iter_mut().filter(|u| u.hidden_from.is_empty());
                // After Alice and Bob, whom the first scenarios ask for.
                if let Some(user) = visible.nth(2) {
                    user.hidden_from = all;
                }
            }
            // One flag for a record: whatever is hidden from somebody is hidden from all.
            Mistake::DecidesAboutUsersByTheTenantOnly => {
                let all: Vec<_> = seen.viewers.iter().map(|v| v.subject_id).collect();
                let hidden = seen.users.iter_mut().filter(|u| !u.hidden_from.is_empty());
                hidden.for_each(|u| u.hidden_from.clone_from(&all));
            }
            Mistake::DecidesAboutGroupsByTheTenantOnly => {
                let all: Vec<_> = seen.viewers.iter().map(|v| v.subject_id).collect();
                let hidden = seen.groups.iter_mut().filter(|g| !g.hidden_from.is_empty());
                hidden.for_each(|g| g.hidden_from.clone_from(&all));
            }
            Mistake::VerifiesForEveryViewer => {
                seen.viewers.iter_mut().for_each(|v| v.may_verify = true);
            }
            Mistake::AHiddenUserIsNotInTheTenant => {
                seen.users.retain(|user| user.hidden_from.is_empty());
            }
            _ => {}
        }
        Self {
            inner: MockIdentityDirectory::new(seen),
            holds,
            mistake,
            users: Cache::default(),
            groups: Cache::default(),
        }
    }

    fn knows_the_tenant(&self, tenant_id: TenantId) -> bool {
        let users = self.holds.users.iter();
        users
            .map(|user| user.info.tenant_id)
            .any(|t| t == tenant_id)
    }

    /// The viewer, as if at home in `tenant_id`.
    fn at_home(ctx: &SecurityContext, tenant_id: TenantId) -> SecurityContext {
        SecurityContext::builder()
            .subject_id(ctx.subject_id())
            .subject_tenant_id(tenant_id.0)
            .build()
            .unwrap()
    }
}

#[async_trait]
impl IdentityDirectoryPluginBackend for Broken {
    async fn get_users(
        &self,
        mut ctx: SecurityContext,
        mut req: GetUsersRequest,
    ) -> Result<GetUsersResponse, CanonicalError> {
        let of_request = |user: &&TestUser| user.info.tenant_id == req.tenant_id;
        let hidden = self.holds.users.iter().filter(of_request);
        let viewer = ctx.subject_id();
        let hidden = hidden.filter(|user| user.hidden_from.contains(&viewer));
        let hidden = hidden.map(|user| user.info.id);
        let asks_for_hidden = hidden.into_iter().any(|id| req.user_ids.contains(&id));
        match self.mistake {
            Mistake::CachesUsersWithoutTheViewer | Mistake::CachesFoundUsersWithoutTheViewer => {
                may_look_up(&ctx, req.tenant_id)?;
                let keeps_missing = self.mistake == Mistake::CachesUsersWithoutTheViewer;
                let read = |id| {
                    let one = GetUsersRequest::new(req.tenant_id, [id]);
                    self.inner.users(ctx.clone(), one).unwrap().users.pop()
                };
                let (tenant_id, ids) = (req.tenant_id, req.user_ids);
                let found = cached(&self.users, keeps_missing, tenant_id, ids, read);
                return Ok(GetUsersResponse::new(found));
            }
            Mistake::AnUnknownTenantHasNoUsers if !self.knows_the_tenant(req.tenant_id) => {
                return Ok(GetUsersResponse::new(Vec::new()));
            }
            Mistake::ReportsAHiddenUser if asks_for_hidden => return Err(denied()),
            Mistake::LetsEveryTenantLookUp => ctx = Self::at_home(&ctx, req.tenant_id),
            Mistake::EmptyForAStranger if ctx.subject_tenant_id() != req.tenant_id.0 => {
                return Ok(GetUsersResponse::new(Vec::new()));
            }
            Mistake::CutsTheBatch => req.user_ids.truncate(MAX_OF_A_BAD_SOURCE),
            Mistake::SkipsAFailedUser => {
                let ids = req.user_ids.into_iter();
                let one_by_one = ids.map(|id| GetUsersRequest::new(req.tenant_id, [id]));
                let found = one_by_one.filter_map(|one| self.inner.users(ctx.clone(), one).ok());
                let found = found.flat_map(|answer| answer.users);
                return Ok(GetUsersResponse::new(found.collect()));
            }
            _ => {}
        }
        let (tenant_id, asked) = (req.tenant_id, req.user_ids.clone());
        let mut answer = self.inner.users(ctx, req)?;
        match self.mistake {
            Mistake::IgnoresTheTenant => {
                let abroad = self.holds.users.iter().map(|user| user.info.clone());
                let abroad = abroad.filter(|user| user.tenant_id != tenant_id);
                let abroad = abroad.filter(|user| asked.contains(&user.id));
                answer.users.extend(abroad);
            }
            Mistake::RepeatsAUser => answer.users.extend_from_within(..),
            Mistake::AddsAUser => {
                let not_asked = self.holds.users.iter().map(|user| user.info.clone());
                let not_asked = not_asked.filter(|user| !asked.contains(&user.id));
                answer.users.extend(not_asked.take(1));
            }
            Mistake::MakesUpADisplayName => {
                for user in &mut answer.users {
                    let username = user.username.clone();
                    user.display_name = user.display_name.take().or(username);
                }
            }
            _ => {}
        }
        Ok(answer)
    }

    async fn get_groups(
        &self,
        mut ctx: SecurityContext,
        req: GetGroupsRequest,
    ) -> Result<GetGroupsResponse, CanonicalError> {
        match self.mistake {
            Mistake::CachesGroupsWithoutTheViewer | Mistake::CachesFoundGroupsWithoutTheViewer => {
                may_look_up(&ctx, req.tenant_id)?;
                let keeps_missing = self.mistake == Mistake::CachesGroupsWithoutTheViewer;
                let read = |id| {
                    let one = GetGroupsRequest::new(req.tenant_id, [id]);
                    self.inner.groups(ctx.clone(), one).unwrap().groups.pop()
                };
                let (tenant_id, ids) = (req.tenant_id, req.group_ids);
                let found = cached(&self.groups, keeps_missing, tenant_id, ids, read);
                return Ok(GetGroupsResponse::new(found));
            }
            Mistake::AnUnknownTenantHasNoGroups if !self.knows_the_tenant(req.tenant_id) => {
                return Ok(GetGroupsResponse::new(Vec::new()));
            }
            Mistake::LetsEveryTenantLookUpGroups => ctx = Self::at_home(&ctx, req.tenant_id),
            Mistake::SkipsAFailedGroup => {
                let ids = req.group_ids.into_iter();
                let one_by_one = ids.map(|id| GetGroupsRequest::new(req.tenant_id, [id]));
                let found = one_by_one.filter_map(|one| self.inner.groups(ctx.clone(), one).ok());
                let found = found.flat_map(|answer| answer.groups);
                return Ok(GetGroupsResponse::new(found.collect()));
            }
            _ => {}
        }
        self.inner.groups(ctx, req)
    }

    async fn is_user_in_tenant(
        &self,
        ctx: SecurityContext,
        req: IsUserInTenantRequest,
    ) -> Result<IsUserInTenantResponse, CanonicalError> {
        if self.mistake == Mistake::LooksUpBeforeThePermission {
            let known = self.holds.users.iter().map(|user| &user.info);
            let user = req.user;
            let mut known = known.filter(|known| known.tenant_id == user.tenant_id);
            if known.all(|known| known.id != user.user_id) {
                return Ok(IsUserInTenantResponse::new(false));
            }
        }
        if self.mistake == Mistake::NobodyIsInAnUnknownTenant
            && !self.knows_the_tenant(req.user.tenant_id)
        {
            return Ok(IsUserInTenantResponse::new(false));
        }
        let answer = self.inner.in_tenant(ctx, req);
        if self.mistake == Mistake::AFailedVerificationIsFalse {
            return Ok(answer.unwrap_or(IsUserInTenantResponse::new(false)));
        }
        answer
    }
}

const MAX_OF_A_BAD_SOURCE: usize = 50;

fn message(panic: &(dyn std::any::Any + Send)) -> String {
    let text = panic.downcast_ref::<String>().cloned();
    let text = text.or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()));
    text.unwrap_or_default()
}

#[tokio::test]
async fn the_suite_finds_every_mistake() {
    for (mistake, expected) in [
        // The text names the half that is wrong. The other one is right.
        (
            Mistake::DecidesAboutUsersByTheTenantOnly,
            "a viewer who may see what another viewer of the tenant may not: other users",
        ),
        (
            Mistake::DecidesAboutGroupsByTheTenantOnly,
            "a viewer who may see what another viewer of the tenant may not: other groups",
        ),
        // Whoever asks first decides: the one who may not see the record, or, when only
        // found records are kept, the one who may.
        (
            Mistake::CachesUsersWithoutTheViewer,
            "a viewer who may see what another viewer of the tenant may not: other users",
        ),
        (
            Mistake::CachesGroupsWithoutTheViewer,
            "a viewer who may see what another viewer of the tenant may not: other groups",
        ),
        (
            Mistake::CachesFoundUsersWithoutTheViewer,
            "a viewer who may not see what another viewer of the tenant may: other users",
        ),
        (
            Mistake::CachesFoundGroupsWithoutTheViewer,
            "a viewer who may not see what another viewer of the tenant may: other groups",
        ),
        (Mistake::AnUnknownTenantHasNoUsers, "or an unknown one"),
        (Mistake::AnUnknownTenantHasNoGroups, "or an unknown one"),
        (Mistake::NobodyIsInAnUnknownTenant, "or an unknown one"),
        (Mistake::ShowsHiddenUsers, "a hidden user"),
        (Mistake::ShowsHiddenGroups, "a hidden group"),
        (Mistake::ReportsAHiddenUser, "a hidden user"),
        (Mistake::IgnoresTheTenant, "a user with every name"),
        (Mistake::RepeatsAUser, "a user is there twice"),
        (Mistake::AddsAUser, "a user with every name"),
        (Mistake::CutsTheBatch, "the maximum of ids"),
        (Mistake::MakesUpADisplayName, "no other name is made up"),
        (
            Mistake::LetsEveryTenantLookUp,
            "a lookup of users by a viewer without the permission",
        ),
        (
            Mistake::LetsEveryTenantLookUpGroups,
            "a lookup of groups by a viewer without the permission",
        ),
        (
            Mistake::EmptyForAStranger,
            "a lookup of users by a viewer without the permission",
        ),
        (
            Mistake::VerifiesForEveryViewer,
            "a verification without the permission of its own",
        ),
        (
            Mistake::LooksUpBeforeThePermission,
            "a verification without the permission of its own",
        ),
        (
            Mistake::AHiddenUserIsNotInTheTenant,
            "the verification of a hidden user",
        ),
    ] {
        let suite = tokio::spawn(directory_conformance::run(move |directory| async move {
            Arc::new(Broken::new(directory, mistake)) as Backend
        }));
        let panic = suite.await.expect_err(expected).into_panic();
        let text = message(panic.as_ref());
        assert!(text.contains(expected), "{expected}: {text}");
    }
}

#[tokio::test]
async fn the_check_finds_a_failure_that_looks_like_an_answer() {
    for (mistake, expected) in [
        (Mistake::SkipsAFailedUser, "not 1 of 2 users"),
        (Mistake::SkipsAFailedGroup, "not 1 of 2 groups"),
        (Mistake::AFailedVerificationIsFalse, "not false"),
    ] {
        let broken = Broken::new(holds(), mistake);
        break_the_source(&broken.inner);
        let check = tokio::spawn(async move {
            directory_conformance::failing_source(&broken, &source()).await;
        });
        let panic = check.await.expect_err(expected).into_panic();
        let text = message(panic.as_ref());
        assert!(text.contains(expected), "{expected}: {text}");
    }
}
