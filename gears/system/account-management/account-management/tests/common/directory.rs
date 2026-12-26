//! What a viewer sees of users and groups: the scenarios that run on `SQLite` and on
//! Postgres, with the plugin of AM over the real database.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use account_management::domain::directory::service::DirectoryService;
use account_management::domain::tenant::TenantRepo;
use account_management::domain::user::point_read::UserPointRead;
use account_management::domain::user_group::model::UserGroupState;
use account_management::identity_plugin::DirectoryPlugin;
use account_management::infra::storage::repo_impl::{
    AmDbProvider, TenantRepoImpl, UserGroupRepoImpl,
};
use account_management_sdk::{
    IdpUser, USER_GROUP_RESOURCE_TYPE as USER_GROUP, USER_RESOURCE_TYPE as USER,
};
use async_trait::async_trait;
use authz_resolver_sdk::constraints::{Constraint, InPredicate, Predicate};
use authz_resolver_sdk::models::{
    Capability, EvaluationRequest, EvaluationResponse, EvaluationResponseContext,
};
use authz_resolver_sdk::{
    AuthZResolverApi, EvaluationBatchRequest, EvaluationBatchResponse, PolicyEnforcer,
};
use identity_resolver_sdk::testing::{TestDirectory, TestViewer, directory_conformance};
use identity_resolver_sdk::{
    GetGroupsRequest, GetUsersRequest, IdentityDirectoryPluginBackend, IsUserInTenantRequest,
    TenantId, UserGroupId, UserId, UserInfo, UserRef,
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{PlatformSecurityContext, SecurityContext, pep_properties};
use uuid::Uuid;

use super::driver_log::logged;
use super::groups::{StoredGroup, insert_groups, insert_stored_groups, this_tenant, whole_tenant};
use super::membership::{Members, TestIdp};
use super::{
    DELETED, Harness, SUSPENDED, ctx_for, mock_policy, seed_active_child, seed_root,
    types_registry_for_users,
};

// ── The plugin ───────────────────────────────────────────────────────

/// The plugin that a process of AM with this database, identity provider and policy
/// binds.
pub fn directory_plugin(
    harness: &Harness,
    idp: &Arc<TestIdp>,
    policy: Arc<dyn AuthZResolverApi>,
) -> DirectoryPlugin {
    let tenants = Arc::clone(&harness.repo) as Arc<dyn TenantRepo>;
    let users = UserPointRead::new(
        Arc::clone(&tenants),
        Arc::clone(idp) as _,
        types_registry_for_users(),
    );
    let outbox = Arc::clone(&harness.outbox);
    let groups = UserGroupRepoImpl::new(Arc::clone(&harness.provider), outbox);
    let enforcer = PolicyEnforcer::new(policy).with_capabilities(vec![Capability::TenantHierarchy]);
    let directory = DirectoryService::new(users, tenants, Arc::new(groups), enforcer);
    DirectoryPlugin::new(directory)
}

/// Decides by the viewer. It says yes to a question about any tenant and limits the
/// answer to the tenant of the viewer, as the policy of the platform does. So it is
/// the plugin that finds out that a tenant is not there.
struct ViewerPolicy {
    viewers: HashMap<Uuid, TestViewer>,
    /// The tenant, the group, and the viewers who may not see it.
    groups: Vec<(Uuid, Uuid, Vec<Uuid>)>,
}

impl ViewerPolicy {
    fn new(directory: &TestDirectory) -> Arc<Self> {
        let viewers = directory.viewers.iter();
        let groups = directory.groups.iter().map(|group| {
            let (tenant, id) = (group.info.tenant_id.0, group.info.id.0);
            (tenant, id, group.hidden_from.clone())
        });
        Arc::new(Self {
            viewers: viewers.map(|viewer| (viewer.subject_id, *viewer)).collect(),
            groups: groups.collect(),
        })
    }

    /// `None` for a viewer without the right.
    fn constraints(&self, request: &EvaluationRequest) -> Option<Vec<Constraint>> {
        let viewer = self.viewers.get(&request.subject.id)?;
        let tenant = viewer.tenant_id.0;
        let resource_type = request.resource.resource_type.as_str();
        match (resource_type, request.action.name.as_str()) {
            (USER, "list") => Some(vec![this_tenant(tenant)]),
            (USER, "tenant_verify") if viewer.may_verify => Some(vec![this_tenant(tenant)]),
            (USER_GROUP, "read") => {
                let visible = self.groups.iter().filter(|(owner, _, hidden_from)| {
                    *owner == tenant && !hidden_from.contains(&viewer.subject_id)
                });
                // An empty list would be a refusal, so one id is always there.
                let ids = visible.map(|(_, id, _)| *id).chain([viewer.subject_id]);
                let mut constraint = whole_tenant(tenant);
                let these = InPredicate::new(pep_properties::RESOURCE_ID, ids);
                constraint.predicates.push(Predicate::In(these));
                Some(vec![constraint])
            }
            _ => None,
        }
    }
}

#[async_trait]
impl AuthZResolverApi for ViewerPolicy {
    async fn evaluate(
        &self,
        _: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        let constraints = self.constraints(&request);
        Ok(EvaluationResponse {
            decision: constraints.is_some(),
            context: EvaluationResponseContext {
                constraints: constraints.unwrap_or_default(),
                deny_reason: None,
            },
        })
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        requests: EvaluationBatchRequest,
    ) -> Result<EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, requests).await
    }
}

// ── The suite of the contract ────────────────────────────────────────

/// `database` gives an empty database each time. AM has one permission for all users
/// of a tenant, so none of them is hidden.
pub async fn the_plugin_passes_the_suite<F>(database: F)
where
    F: AsyncFn(usize) -> Harness,
{
    let databases = AtomicUsize::new(0);
    directory_conformance::run_without_hidden_users(|directory| async {
        let harness = database(databases.fetch_add(1, Ordering::SeqCst)).await;
        let idp = Arc::new(TestIdp::default());
        let plugin = plugin_with(&harness, &idp, directory).await;
        Arc::new(plugin) as Arc<dyn IdentityDirectoryPluginBackend>
    })
    .await;
}

/// The plugin of a process that has exactly this directory.
pub async fn plugin_with(
    harness: &Harness,
    idp: &Arc<TestIdp>,
    directory: TestDirectory,
) -> DirectoryPlugin {
    let policy = ViewerPolicy::new(&directory);
    let of_viewers = directory.viewers.iter().map(|viewer| viewer.tenant_id.0);
    let mut tenants: Vec<_> = of_viewers.collect();
    tenants.sort_unstable();
    tenants.dedup();
    if let Some((root, children)) = tenants.split_first() {
        seed_root(harness, *root).await;
        for child in children {
            seed_active_child(harness, *child, *root, &child.to_string(), 1).await;
        }
    }
    for user in directory.users {
        idp.insert(user.info.tenant_id.0, record_of(user.info));
    }
    let groups = directory.groups.into_iter().map(|group| StoredGroup {
        tenant_id: group.info.tenant_id.0,
        id: group.info.id.0,
        name: group.info.name,
        state: UserGroupState::Active,
        members: Vec::new(),
    });
    insert_stored_groups(&harness.provider, groups.collect()).await;
    directory_plugin(harness, idp, policy)
}

/// The user as the identity provider has it.
fn record_of(info: UserInfo) -> IdpUser {
    let mut user = IdpUser::new(info.id.0, info.username.unwrap_or_default());
    user.first_name = info.first_name;
    user.last_name = info.last_name;
    user.display_name = info.display_name;
    user.email = info.email;
    user
}

// ── The scenarios ────────────────────────────────────────────────────

/// One test per scenario, as [`membership_scenarios`].
macro_rules! directory_scenarios {
    ($setup:path) => {
        directory_scenarios! { $setup =>
            any_number_of_groups_takes_one_statement
            a_change_is_visible_at_the_next_question
            a_viewer_of_the_whole_tree_learns_nothing_about_tenants
            an_outage_of_the_provider_leaves_one_warning
        }
    };
    ($setup:path => $($scenario:ident)+) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn $scenario() {
                let (harness, _database) = $setup().await;
                crate::common::directory::$scenario(harness).await;
            }
        )+
    };
}

/// The names of these users as the viewer gets them.
async fn usernames(
    directory: &dyn IdentityDirectoryPluginBackend,
    viewer: SecurityContext,
    tenant: Uuid,
    users: &[Uuid],
) -> Result<Vec<String>, CanonicalError> {
    let users = users.iter().map(|user| UserId(*user));
    let request = GetUsersRequest::new(TenantId(tenant), users);
    let found = directory.get_users(viewer, request).await?.users;
    let names = found.into_iter().map(|user| user.username.expect("a name"));
    Ok(names.collect())
}

/// The ids of these groups with the names, as the viewer gets them.
async fn groups(
    directory: &dyn IdentityDirectoryPluginBackend,
    viewer: SecurityContext,
    tenant: Uuid,
    groups: &[Uuid],
) -> Result<BTreeMap<Uuid, String>, CanonicalError> {
    let groups = groups.iter().map(|group| UserGroupId(*group));
    let request = GetGroupsRequest::new(TenantId(tenant), groups);
    let found = directory.get_groups(viewer, request).await?.groups;
    let groups = found.into_iter().map(|group| (group.id.0, group.name));
    Ok(groups.collect())
}

async fn is_in_tenant(
    directory: &dyn IdentityDirectoryPluginBackend,
    viewer: SecurityContext,
    tenant: Uuid,
    user: Uuid,
) -> Result<bool, CanonicalError> {
    let user = UserRef::new(TenantId(tenant), UserId(user));
    let request = IsUserInTenantRequest::new(user);
    let answer = directory.is_user_in_tenant(viewer, request).await?;
    Ok(answer.in_tenant)
}

/// The errors of the three questions about this tenant.
pub async fn errors(
    directory: &dyn IdentityDirectoryPluginBackend,
    viewer: &SecurityContext,
    tenant: Uuid,
) -> Vec<CanonicalError> {
    let (viewer, one) = (|| viewer.clone(), Uuid::new_v4());
    let users = usernames(directory, viewer(), tenant, &[one]).await;
    let of_groups = groups(directory, viewer(), tenant, &[one]).await;
    let in_tenant = is_in_tenant(directory, viewer(), tenant, one).await;
    vec![
        users.expect_err("no users"),
        of_groups.expect_err("no groups"),
        in_tenant.expect_err("no answer"),
    ]
}

/// A viewer of the root tenant who may see everything in the tree.
fn everything(m: &Members) -> (DirectoryPlugin, SecurityContext) {
    let plugin = directory_plugin(&m.harness, &m.idp, mock_policy());
    (plugin, ctx_for(m.tenant))
}

/// One statement for the tenant and one for the groups. A group that is being deleted
/// has a name too.
pub async fn any_number_of_groups_takes_one_statement(harness: Harness) {
    let m = Members::new(harness).await;
    let (directory, viewer) = everything(&m);
    for count in [1, 100] {
        let asked = insert_groups(&m.harness.provider, m.tenant, count, &[]).await;
        m.begin_deletion(asked[0]).await;

        let read = groups(&directory, viewer.clone(), m.tenant, &asked);
        let (found, log) = logged(read).await;

        // The name of such a group is its id.
        let expected = asked.iter().map(|id| (*id, id.to_string())).collect();
        assert_eq!(found.expect("the groups"), expected);
        let statements = log.statements();
        assert_eq!(statements.len(), 2, "{count} groups: {log:?}");
        let of_groups = statements.iter().filter(|sql| sql.contains("user_groups"));
        assert_eq!(of_groups.count(), 1, "{log:?}");
    }
}

/// AM keeps no name and no answer.
pub async fn a_change_is_visible_at_the_next_question(harness: Harness) {
    let m = Members::new(harness).await;
    let (directory, viewer) = everything(&m);
    let user = m.idp.user(m.tenant);
    let names = async || usernames(&directory, viewer.clone(), m.tenant, &[user]).await;
    let in_tenant = async || is_in_tenant(&directory, viewer.clone(), m.tenant, user).await;
    assert_eq!(names().await.expect("the user"), ["user"]);
    assert!(in_tenant().await.expect("an answer"));

    m.idp.insert(m.tenant, IdpUser::new(user, "renamed"));
    assert_eq!(names().await.expect("the user"), ["renamed"]);

    m.idp.delete(m.tenant, user);
    assert!(names().await.expect("nobody").is_empty());
    assert!(!in_tenant().await.expect("an answer"));
}

/// The policy lets the viewer see every tenant that there is. A tenant that is not
/// there, one that is suspended and one that is deleted still look the same.
pub async fn a_viewer_of_the_whole_tree_learns_nothing_about_tenants(harness: Harness) {
    let m = Members::new(harness).await;
    let (directory, viewer) = everything(&m);
    let user = m.idp.user(m.child);
    let group = m.group_in(m.child).await;
    let of_child = usernames(&directory, viewer.clone(), m.child, &[user]).await;
    assert_eq!(of_child.expect("the user"), ["user"]);
    let of_child = groups(&directory, viewer.clone(), m.child, &[group]).await;
    assert_eq!(of_child.expect("the group").len(), 1);
    let reads = m.idp.reads();

    let mut refusals = errors(&directory, &viewer, Uuid::new_v4()).await;
    for status in [SUSPENDED, DELETED] {
        m.set_status(m.child, status).await;
        refusals.extend(errors(&directory, &viewer, m.child).await);
    }

    assert_eq!(refusals.len(), 9);
    for refusal in &refusals {
        assert_eq!(refusal.status_code(), 403, "{refusal:?}");
        assert_eq!(format!("{refusal:?}"), format!("{:?}", refusals[0]));
    }
    assert_eq!(m.idp.reads(), reads, "nobody asks about a user");
}

/// One for each question on the whole way out of the plugin, and nothing about the
/// user.
pub async fn an_outage_of_the_provider_leaves_one_warning(harness: Harness) {
    let m = Members::new(harness).await;
    let (directory, viewer) = everything(&m);
    let user = m.idp.user(m.tenant);
    m.idp.set_down(true);

    let asked = [user];
    let names = usernames(&directory, viewer.clone(), m.tenant, &asked);
    let (names, of_names) = logged(names).await;
    let in_tenant = logged(is_in_tenant(&directory, viewer, m.tenant, user));
    let (in_tenant, of_tenant) = in_tenant.await;

    for (err, log, question) in [
        (names.expect_err("no names"), of_names, "get_users"),
        (
            in_tenant.expect_err("no answer"),
            of_tenant,
            "is_user_in_tenant",
        ),
    ] {
        assert_eq!(err.status_code(), 503, "{err:?}");
        let [line] = log.warnings()[..] else {
            panic!("one warning, got {log:?}");
        };
        for part in [question, "unavailable", &m.tenant.to_string()] {
            assert!(line.contains(part), "no {part} in: {line}");
        }
        assert!(log.errors().is_empty(), "{log:?}");
        assert!(!log.contains(&user.to_string()), "{log:?}");
    }
}

/// `gone` is a pool of its own to the same database. Nobody is refused because it is
/// closed, and nobody gets an empty answer.
pub async fn a_database_that_is_gone_is_an_outage(harness: Harness, gone: Arc<AmDbProvider>) {
    let m = Members::new(harness).await;
    let without_database = Harness {
        repo: Arc::new(TenantRepoImpl::new(Arc::clone(&gone))),
        provider: Arc::clone(&gone),
        outbox: Arc::clone(&m.harness.outbox),
    };
    let directory = directory_plugin(&without_database, &m.idp, mock_policy());
    gone.db().close().await.expect("close");

    for err in errors(&directory, &ctx_for(m.tenant), m.tenant).await {
        assert_eq!(err.status_code(), 503, "{err:?}");
    }
}

/// `without_tables` is a pool to an empty database. The driver reports a missing table
/// as it reports a connection that is lost during a statement.
pub async fn a_read_of_groups_without_an_answer_is_an_outage(
    harness: Harness,
    without_tables: Arc<AmDbProvider>,
) {
    let m = Members::new(harness).await;
    let without_groups = Harness {
        repo: Arc::clone(&m.harness.repo),
        provider: without_tables,
        outbox: Arc::clone(&m.harness.outbox),
    };
    let directory = directory_plugin(&without_groups, &m.idp, mock_policy());

    let (viewer, any) = (ctx_for(m.tenant), [Uuid::new_v4()]);

    let read = groups(&directory, viewer, m.tenant, &any).await;

    let err = read.expect_err("no groups");
    assert_eq!(err.status_code(), 503, "{err:?}");
}
