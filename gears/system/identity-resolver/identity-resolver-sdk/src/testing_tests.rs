//! The mock has the real semantics, and the suite finds the mistakes that it is
//! there for.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::*;
use crate::ext::IdentityResolverApiExt;
use crate::ids::UserRef;

const TENANT: TenantId = TenantId(Uuid::from_u128(0x7e4a));
const USER: UserId = UserId(Uuid::from_u128(0x000a_11ce));
const COLLEAGUE: UserId = UserId(Uuid::from_u128(0x000b_0b00));
const VIEWER: TestViewer = TestViewer::new(Uuid::from_u128(0x51ee), TENANT).with_verification();

type Backend = Arc<dyn IdentityResolverPluginBackend>;

fn holds() -> TestRecords {
    let user = |id| UserInfo::new(id, TENANT).with_username("a-name");
    TestRecords::new()
        .with_users([user(USER), user(COLLEAGUE)])
        .with_viewers([VIEWER])
}

fn users() -> GetUsersRequest {
    GetUsersRequest::new(TENANT, [USER])
}

fn in_tenant() -> IsUserInTenantRequest {
    IsUserInTenantRequest::new(TENANT, USER)
}

fn unavailable() -> CanonicalError {
    CanonicalError::service_unavailable().create()
}

#[tokio::test]
async fn the_mock_passes_the_suite() {
    conformance::run(|records| async { Arc::new(MockIdentityResolver::new(records)) as Backend })
        .await;
}

/// A provider that demands a username, which nobody else in the tenant has, and that has no
/// display name of its own. It forms one from the first and the last name, and has none for a
/// user without both. `lost` counts the users whose stored display name it cannot give.
fn strict_provider(mut holds: TestRecords, lost: &AtomicUsize) -> MockIdentityResolver {
    let mut usernames = HashSet::new();
    for TestUser { info, .. } in &mut holds.users {
        let username = info.username.clone().expect("a username");
        assert!(usernames.insert((info.tenant_id, username)), "twice");
        let names = [&info.first_name, &info.last_name];
        let names: Vec<_> = names.into_iter().flatten().cloned().collect();
        let formed = (!names.is_empty()).then(|| names.join(" "));
        if info.display_name.is_some() && formed.is_none() {
            lost.fetch_add(1, Ordering::SeqCst);
        }
        info.display_name = formed;
    }
    MockIdentityResolver::new(holds)
}

/// The contract allows such a provider, so it passes with every rule. The suite has a user with
/// a display name and no other name, and accepts that this provider shows none for them.
#[tokio::test]
async fn the_suite_has_only_users_that_a_strict_provider_can_hold() {
    let lost = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&lost);
    let suite = conformance::Suite::new().run(move |records| {
        let provider = strict_provider(records, &counter);
        async move { Arc::new(provider) as Backend }
    });

    suite.await;

    assert!(lost.load(Ordering::SeqCst) > 0, "nobody without both names");
}

/// Why `suite` refuses the mock, or the mock with `mistake`. `None` when it passes.
async fn failure_of(suite: conformance::Suite, mistake: Option<Mistake>) -> Option<String> {
    let run = suite.run(move |records| async move {
        match mistake {
            None => Arc::new(MockIdentityResolver::new(records)) as Backend,
            Some(mistake) => Arc::new(Broken::new(records, mistake)) as Backend,
        }
    });
    let failure = tokio::spawn(run).await.err()?.into_panic();
    Some(message(failure.as_ref()))
}

/// One permission for all users of a tenant is no mistake, and neither is a lookup for
/// every subject of a tenant. A plugin says so, and the suite holds it to the other rules.
#[tokio::test]
async fn a_plugin_can_leave_a_rule_out_and_keeps_the_others() {
    let all_visible = conformance::Suite::new().without_hidden_users();
    let everybody_looks_up = conformance::Suite::new().without_lookup_permission();
    let neither = all_visible.without_lookup_permission();
    let (shows_hidden, tenant_only) = (Mistake::ShowsHiddenUsers, Mistake::LetsTheTenantLookUp);
    for (suite, passes) in [
        (all_visible, &[shows_hidden][..]),
        (everybody_looks_up, &[tenant_only]),
        (neither, &[shows_hidden, tenant_only]),
    ] {
        assert_eq!(failure_of(suite, None).await, None, "{suite:?}");
        for mistake in passes {
            assert_eq!(failure_of(suite, Some(*mistake)).await, None, "{suite:?}");
        }
    }
    let (hidden, look_up) = (
        "a hidden user",
        "a lookup by a viewer of the tenant without the permission",
    );
    for (suite, mistake, expected) in [
        (everybody_looks_up, shows_hidden, hidden),
        (all_visible, tenant_only, look_up),
        (
            neither,
            Mistake::HidesAUserWhomAllMaySee,
            "a user whom every viewer may see",
        ),
        (neither, Mistake::IgnoresTheTenant, "a user with every name"),
        (
            neither,
            Mistake::LetsEveryTenantLookUp,
            "a lookup by a viewer of another tenant",
        ),
        (
            neither,
            Mistake::VerifiesForEveryViewer,
            "a verification without the permission of its own",
        ),
    ] {
        let text = failure_of(suite, Some(mistake)).await.expect(expected);
        assert!(text.contains(expected), "{suite:?}, {expected}: {text}");
    }
}

#[tokio::test]
async fn the_mock_answers_from_what_it_holds_and_records_the_calls() {
    let mock = MockIdentityResolver::new(holds());
    let api: &dyn IdentityResolverApi = &mock;
    let ctx = || VIEWER.context();

    assert_eq!(api.get_users(ctx(), users()).await.unwrap().users.len(), 1);
    let answer = api.is_user_in_tenant(ctx(), in_tenant()).await.unwrap();
    assert!(answer.in_tenant);
    mock.set(TestRecords::new().with_viewers([VIEWER]));
    assert!(
        api.get_users(ctx(), users())
            .await
            .unwrap()
            .users
            .is_empty()
    );

    assert_eq!(mock.user_calls(), [users(), users()]);
    assert_eq!(mock.in_tenant_calls(), [in_tenant()]);
    assert_eq!(mock.call_count(), 3);
    let viewers = mock.viewers();
    assert!(viewers.iter().all(|c| c.subject_id() == VIEWER.subject_id));
    assert_eq!(
        format!("{mock:?}"),
        "MockIdentityResolver { users: 0, calls: 3 }"
    );
}

#[tokio::test]
async fn the_mock_fails_both_operations() {
    let mock = MockIdentityResolver::new(holds());
    mock.fail_with(unavailable());
    let api: &dyn IdentityResolverApi = &mock;
    let ctx = || VIEWER.context();

    let errors = [
        api.get_users(ctx(), users()).await.map(drop),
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
    let mock = MockIdentityResolver::new(holds());
    let api: &dyn IdentityResolverApi = &mock;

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

/// The colleague cannot be read.
fn failing() -> conformance::FailingProvider {
    conformance::FailingProvider::new(VIEWER.context(), TENANT, [USER, COLLEAGUE])
}

fn break_the_provider(mock: &MockIdentityResolver) {
    mock.fail_for(COLLEAGUE, unavailable());
}

#[tokio::test]
async fn a_failed_part_of_the_mock_fails_the_call() {
    let mock = MockIdentityResolver::new(holds());
    break_the_provider(&mock);

    conformance::failing_provider(&mock, &failing()).await;

    // Also through the lookup of one user: this is no `NotFound`.
    let api: &dyn IdentityResolverApi = &mock;
    let user = UserRef::new(TENANT, COLLEAGUE);
    let err = api.get_user(VIEWER.context(), user).await;
    assert!(matches!(
        err,
        Err(CanonicalError::ServiceUnavailable { .. })
    ));
}

/// Whoever has no permission in the records gets the same refusal, for each of the two
/// operations.
#[tokio::test]
async fn the_mock_answers_nobody_without_the_permission() {
    let subject = |n: u128| Uuid::from_u128(0x51f0 + n);
    let another_tenant = TenantId(Uuid::from_u128(0x7e4b));
    let verifies_only = TestViewer::new(subject(1), TENANT)
        .without_lookup()
        .with_verification();
    let looks_up_only = TestViewer::new(subject(2), TENANT);
    let stranger = TestViewer::new(subject(3), another_tenant).with_verification();
    let unlisted = TestViewer::new(subject(4), TENANT).with_verification();
    let mock = MockIdentityResolver::new(holds().with_viewers([
        VIEWER,
        verifies_only,
        looks_up_only,
        stranger,
    ]));
    let api: &dyn IdentityResolverApi = &mock;

    let refusal = format!("{:?}", denied());
    for (viewer, looks_up, verifies) in [
        (VIEWER, true, true),
        (verifies_only, false, true),
        (looks_up_only, true, false),
        (stranger, false, false),
        (unlisted, false, false),
    ] {
        let found = api.get_users(viewer.context(), users()).await.map(drop);
        let answer = api.is_user_in_tenant(viewer.context(), in_tenant()).await;
        for (answer, allowed) in [(found, looks_up), (answer.map(drop), verifies)] {
            let refused = answer.err().map(|err| format!("{err:?}"));
            assert_eq!(refused, (!allowed).then(|| refusal.clone()), "{viewer:?}");
        }
    }
}

/// The resolver reports a provider that was too slow as an outage as well.
#[tokio::test]
async fn a_provider_that_is_too_slow_passes_the_check() {
    let mock = MockIdentityResolver::new(holds());
    let slow = Provider::deadline_exceeded("too slow").create();
    mock.fail_for(COLLEAGUE, slow);

    conformance::failing_provider(&mock, &failing()).await;
}

/// The viewer decides, and not only their tenant.
#[tokio::test]
async fn the_mock_hides_a_user_from_one_viewer_only() {
    let another = TestViewer::new(Uuid::from_u128(0x51ef), TENANT);
    let user = TestUser::new(UserInfo::new(USER, TENANT)).hidden_from([&another]);
    let holds = TestRecords::new().with_users([user]);
    let holds = holds.with_viewers([VIEWER, another]);
    let mock = MockIdentityResolver::new(holds);
    let api: &dyn IdentityResolverApi = &mock;

    for (viewer, expected) in [(VIEWER, 1), (another, 0), (VIEWER, 1)] {
        let found = api.get_users(viewer.context(), users()).await.unwrap();
        assert_eq!(found.users.len(), expected);
    }
}

/// A mistake that a plugin can make.
#[derive(Clone, Copy, PartialEq)]
enum Mistake {
    DecidesAboutUsersByTheTenantOnly,
    CachesUsersWithoutTheViewer,
    CachesFoundUsersWithoutTheViewer,
    AnUnknownTenantHasNoUsers,
    NobodyIsInAnUnknownTenant,
    ShowsHiddenUsers,
    HidesAUserWhomAllMaySee,
    ReportsAHiddenUser,
    IgnoresTheTenant,
    RepeatsAUser,
    AddsAUser,
    CutsTheBatch,
    MakesUpADisplayName,
    SplitsADisplayName,
    NamesTheUserInARefusal,
    QuotesANameInARefusal,
    RefusesAMissingUserDifferently,
    RefusesAnUnknownTenantDifferently,
    LetsEveryTenantLookUp,
    LetsTheTenantLookUp,
    LooksUpWithAnyPermission,
    EmptyForAStranger,
    VerifiesForEveryViewer,
    VerifiesOnlyWithBothPermissions,
    LooksUpBeforeThePermission,
    AHiddenUserIsNotInTheTenant,
    SkipsAFailedUser,
    AFailedLookupIsARefusal,
    AFailedVerificationIsFalse,
    AFailedVerificationIsARefusal,
}

/// What was found for a tenant and an id, whoever asked.
type Cache = Mutex<HashMap<(TenantId, UserId), Option<UserInfo>>>;

/// The users `ids` from `cache`. One that is not in it comes from `read`. Without
/// `keeps_missing` the cache keeps only what was found.
fn cached(
    cache: &Cache,
    keeps_missing: bool,
    tenant_id: TenantId,
    ids: Vec<UserId>,
    read: impl Fn(UserId) -> Option<UserInfo>,
) -> Vec<UserInfo> {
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
    inner: MockIdentityResolver,
    holds: TestRecords,
    mistake: Mistake,
    users: Cache,
}

impl Broken {
    fn new(holds: TestRecords, mistake: Mistake) -> Self {
        let mut seen = holds.clone();
        match mistake {
            Mistake::ShowsHiddenUsers => {
                seen.users.iter_mut().for_each(|u| u.hidden_from.clear());
            }
            Mistake::HidesAUserWhomAllMaySee => {
                let all: Vec<_> = seen.viewers.iter().map(|v| v.subject_id).collect();
                let mut visible = seen.users.iter_mut().filter(|u| u.hidden_from.is_empty());
                // After Alice and Bob, whom the first scenarios ask for.
                if let Some(user) = visible.nth(2) {
                    user.hidden_from = all;
                }
            }
            // One flag for a user: whoever is hidden from somebody is hidden from all.
            Mistake::DecidesAboutUsersByTheTenantOnly => {
                let all: Vec<_> = seen.viewers.iter().map(|v| v.subject_id).collect();
                let hidden = seen.users.iter_mut().filter(|u| !u.hidden_from.is_empty());
                hidden.for_each(|u| u.hidden_from.clone_from(&all));
            }
            // It compares the tenant of the viewer with the one of the request, and nothing else.
            Mistake::LetsTheTenantLookUp => {
                seen.viewers.iter_mut().for_each(|v| v.may_look_up = true);
            }
            Mistake::LooksUpWithAnyPermission => {
                let viewers = seen.viewers.iter_mut();
                viewers.for_each(|v| v.may_look_up |= v.may_verify);
            }
            Mistake::VerifiesForEveryViewer => {
                seen.viewers.iter_mut().for_each(|v| v.may_verify = true);
            }
            Mistake::VerifiesOnlyWithBothPermissions => {
                let viewers = seen.viewers.iter_mut();
                viewers.for_each(|v| v.may_verify &= v.may_look_up);
            }
            Mistake::AHiddenUserIsNotInTheTenant => {
                seen.users.retain(|user| user.hidden_from.is_empty());
            }
            _ => {}
        }
        Self {
            inner: MockIdentityResolver::new(seen),
            holds,
            mistake,
            users: Cache::default(),
        }
    }

    fn knows_the_tenant(&self, tenant_id: TenantId) -> bool {
        let users = self.holds.users.iter();
        users
            .map(|user| user.info.tenant_id)
            .any(|t| t == tenant_id)
    }

    /// The refusal `err` of a lookup, with what the mistake adds to it. Any other error
    /// stays as it is.
    fn refusal(
        &self,
        tenant_id: TenantId,
        asked: &[UserId],
        err: CanonicalError,
    ) -> CanonicalError {
        if !matches!(err, CanonicalError::PermissionDenied { .. }) {
            return err;
        }
        let known = |id: &UserId| {
            let users = self.holds.users.iter().map(|user| &user.info);
            users
                .filter(|user| user.tenant_id == tenant_id)
                .find(|user| user.id == *id)
        };
        let reason = match self.mistake {
            Mistake::NamesTheUserInARefusal => asked.first().map(|id| format!("NO_{}", id.0)),
            Mistake::QuotesANameInARefusal => {
                let name = asked.iter().find_map(known);
                name.and_then(|user| user.username.clone())
            }
            Mistake::RefusesAMissingUserDifferently
                if asked.iter().all(|id| known(id).is_none()) =>
            {
                Some("NO_SUCH_USER".to_owned())
            }
            Mistake::RefusesAnUnknownTenantDifferently if !self.knows_the_tenant(tenant_id) => {
                Some("NO_SUCH_TENANT".to_owned())
            }
            _ => None,
        };
        match reason {
            Some(reason) => Provider::permission_denied().with_reason(reason).create(),
            None => err,
        }
    }

    /// Somebody who may look up the users of `tenant_id`.
    fn somebody_of(&self, tenant_id: TenantId) -> Option<SecurityContext> {
        let mut viewers = self.holds.viewers.iter();
        let viewer = viewers.find(|v| v.may_look_up && v.tenant_id == tenant_id);
        viewer.map(TestViewer::context)
    }
}

#[async_trait]
impl IdentityResolverPluginBackend for Broken {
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
        let abroad = ctx.subject_tenant_id() != req.tenant_id.0;
        match self.mistake {
            Mistake::CachesUsersWithoutTheViewer | Mistake::CachesFoundUsersWithoutTheViewer => {
                // The permission is checked for each call. Only the users are kept.
                self.inner.users(ctx.clone(), req.clone())?;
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
            Mistake::LetsEveryTenantLookUp if abroad => {
                ctx = self.somebody_of(req.tenant_id).unwrap_or(ctx);
            }
            Mistake::EmptyForAStranger if abroad => {
                return Ok(GetUsersResponse::new(Vec::new()));
            }
            Mistake::CutsTheBatch => req.user_ids.truncate(MAX_OF_A_BAD_PROVIDER),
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
        let answer = self.inner.users(ctx, req);
        if self.mistake == Mistake::AFailedLookupIsARefusal {
            return answer.map_err(|_| denied());
        }
        let mut answer = answer.map_err(|err| self.refusal(tenant_id, &asked, err))?;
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
            Mistake::SplitsADisplayName => {
                for user in &mut answer.users {
                    let shown = user.display_name.clone().unwrap_or_default();
                    let split = shown.split_once(' ');
                    let (first, last) = split.map_or((None, None), |(a, b)| (Some(a), Some(b)));
                    user.first_name = user.first_name.take().or(first.map(str::to_owned));
                    user.last_name = user.last_name.take().or(last.map(str::to_owned));
                }
            }
            _ => {}
        }
        Ok(answer)
    }

    async fn is_user_in_tenant(
        &self,
        ctx: SecurityContext,
        req: IsUserInTenantRequest,
    ) -> Result<IsUserInTenantResponse, CanonicalError> {
        if self.mistake == Mistake::LooksUpBeforeThePermission {
            let known = self.holds.users.iter().map(|user| &user.info);
            let mut known = known.filter(|known| known.tenant_id == req.tenant_id);
            if known.all(|known| known.id != req.user_id) {
                return Ok(IsUserInTenantResponse::new(false));
            }
        }
        if self.mistake == Mistake::NobodyIsInAnUnknownTenant
            && !self.knows_the_tenant(req.tenant_id)
        {
            return Ok(IsUserInTenantResponse::new(false));
        }
        let answer = self.inner.in_tenant(ctx, req);
        match self.mistake {
            Mistake::AFailedVerificationIsFalse => {
                Ok(answer.unwrap_or(IsUserInTenantResponse::new(false)))
            }
            Mistake::AFailedVerificationIsARefusal => answer.map_err(|_| denied()),
            _ => answer,
        }
    }
}

const MAX_OF_A_BAD_PROVIDER: usize = 50;

fn message(panic: &(dyn std::any::Any + Send)) -> String {
    let text = panic.downcast_ref::<String>().cloned();
    let text = text.or_else(|| panic.downcast_ref::<&str>().map(|text| (*text).to_owned()));
    text.unwrap_or_default()
}

#[tokio::test]
async fn the_suite_finds_every_mistake() {
    for (mistake, expected) in [
        (
            Mistake::DecidesAboutUsersByTheTenantOnly,
            "a viewer who may see what another viewer of the tenant may not: other users",
        ),
        // Whoever asks first decides: the one who may not see the user, or, when only
        // found users are kept, the one who may.
        (
            Mistake::CachesUsersWithoutTheViewer,
            "a viewer who may see what another viewer of the tenant may not: other users",
        ),
        (
            Mistake::CachesFoundUsersWithoutTheViewer,
            "a viewer who may not see what another viewer of the tenant may: other users",
        ),
        (Mistake::AnUnknownTenantHasNoUsers, "or an unknown one"),
        (Mistake::NobodyIsInAnUnknownTenant, "or an unknown one"),
        (Mistake::ShowsHiddenUsers, "a hidden user"),
        (Mistake::ReportsAHiddenUser, "a hidden user"),
        (Mistake::IgnoresTheTenant, "a user with every name"),
        (Mistake::RepeatsAUser, "a user is there twice"),
        (Mistake::AddsAUser, "a user with every name"),
        (Mistake::CutsTheBatch, "the maximum of ids"),
        (Mistake::MakesUpADisplayName, "no other name is made up"),
        (
            Mistake::SplitsADisplayName,
            "no first or last name is made up",
        ),
        // A refusal that says more than "no": the four checks of a refusal.
        (
            Mistake::NamesTheUserInARefusal,
            "the id of a user is in the error",
        ),
        (Mistake::QuotesANameInARefusal, "a name is in the error"),
        (
            Mistake::RefusesAMissingUserDifferently,
            "the refusal says whether the user exists",
        ),
        (
            Mistake::RefusesAnUnknownTenantDifferently,
            "the refusal says whether the tenant exists",
        ),
        (
            Mistake::LetsEveryTenantLookUp,
            "a lookup by a viewer of another tenant",
        ),
        (
            Mistake::LetsTheTenantLookUp,
            "a lookup by a viewer of the tenant without the permission: an answer",
        ),
        (
            Mistake::LooksUpWithAnyPermission,
            "a lookup by a viewer of the tenant without the permission: an answer",
        ),
        (
            Mistake::EmptyForAStranger,
            "a lookup by a viewer of another tenant",
        ),
        (
            Mistake::VerifiesForEveryViewer,
            "a verification without the permission of its own",
        ),
        (
            Mistake::VerifiesOnlyWithBothPermissions,
            "a verification by a viewer who may not look up",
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
        let text = failure_of(conformance::Suite::new(), Some(mistake)).await;
        let text = text.expect(expected);
        assert!(text.contains(expected), "{expected}: {text}");
    }
}

/// An outage must not look like an answer, and not like a missing permission either.
#[tokio::test]
async fn the_check_finds_a_failure_that_does_not_look_like_an_outage() {
    for (mistake, expected) in [
        (Mistake::SkipsAFailedUser, "not 1 of 2 users"),
        (Mistake::AFailedLookupIsARefusal, "not PermissionDenied"),
        (Mistake::AFailedVerificationIsFalse, "not false"),
        (
            Mistake::AFailedVerificationIsARefusal,
            "not PermissionDenied",
        ),
    ] {
        let broken = Broken::new(holds(), mistake);
        break_the_provider(&broken.inner);
        let check = tokio::spawn(async move {
            conformance::failing_provider(&broken, &failing()).await;
        });
        let panic = check.await.expect_err(expected).into_panic();
        let text = message(panic.as_ref());
        assert!(text.contains(expected), "{expected}: {text}");
    }
}
