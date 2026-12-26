//! The guard that AM has in Resource Group, in a process with the real gears of
//! both. See `process.rs`.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;
#[path = "common/process.rs"]
mod process;

use std::sync::Arc;

use account_management_sdk::gts::USER_GROUP_RG_TYPE_CODE;
use account_management_sdk::{AccountManagementClient, USER_RESOURCE_TYPE};
use authz_resolver_sdk::constraints::{Constraint, EqPredicate, Predicate};
use resource_group_sdk::{CreateGroupRequest, ResourceGroupApi};
use serde_json::{Value, json};
use toolkit::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_gts::gts_id;
use toolkit_odata::ODataQuery;
use toolkit_security::{SecurityContext, pep_properties};
use uuid::Uuid;

use common::groups::{Granted, whole_tenant};
use common::membership::TestIdp;
use common::{Harness, ctx_for, seed_root};
use process::{Data, Process};

/// Derived from the group type of AM.
const TEAM: &str = gts_id!("cf.core.rg.group.v2~cf.core.am.user_group.v1~cf.test.am.team.v1~");
/// A group type of another gear, whose members are users too. Its name begins
/// like the one of AM.
const CLASS: &str = gts_id!("cf.core.rg.group.v2~cf.core.am.user_group_of_a_class.v1~");
const TYPES: [&str; 3] = [USER_GROUP_RG_TYPE_CODE, TEAM, CLASS];

fn derived_type(id: &str, base: &str, more: &Value) -> (String, Value) {
    let mut schema = json!({
        "$id": format!("gts://{id}"),
        "$schema": "http://json-schema.org/draft-07/schema#",
        "type": "object",
        "allOf": [{ "$ref": format!("gts://{base}") }],
    });
    let more = more.as_object().expect("an object").clone();
    schema.as_object_mut().expect("an object").extend(more);
    (id.to_owned(), schema)
}

/// AM finds the tenant itself by its id, and everything in it by its owner.
fn itself(tenant: Uuid) -> Constraint {
    let id = EqPredicate::new(pep_properties::RESOURCE_ID, tenant);
    Constraint {
        predicates: vec![Predicate::Eq(id)],
    }
}

struct Deployment {
    data: Data,
    idp: Arc<TestIdp>,
    tenant: Uuid,
}

impl Deployment {
    async fn new() -> Self {
        let deployment = Self {
            data: Data::new(),
            idp: Arc::default(),
            tenant: Uuid::new_v4(),
        };
        deployment.run(false, async |_| ()).await;
        let seed = async |am: &Harness| seed_root(am, deployment.tenant).await;
        deployment.data.in_am(seed).await;
        deployment
    }

    /// Do `work` with the clients of a process whose `user_groups.enabled` is
    /// `native`.
    async fn run<T>(&self, native: bool, work: impl AsyncFnOnce(Clients) -> T) -> T {
        let process = Process {
            user_groups: json!({ "enabled": native }),
            idp: Some(Arc::clone(&self.idp) as _),
            authorization: Granted::policy(vec![whole_tenant(self.tenant), itself(self.tenant)]),
            types: vec![
                derived_type(TEAM, USER_GROUP_RG_TYPE_CODE, &json!({})),
                derived_type(
                    CLASS,
                    gts_id!("cf.core.rg.group.v2~"),
                    &json!({ "x-gts-traits": { "membership_type": gts_id!(
                        "cf.core.rg.group_membership.v1~cf.core.am.user_group_member.v1~"
                    ) } }),
                ),
            ],
            ..Process::without_authority("disabled")
        };
        let ctx = ctx_for(self.tenant);
        let work = async |hub: &ClientHub| {
            work(Clients {
                rg: hub.get::<dyn ResourceGroupApi>().expect("RG"),
                am: hub.get::<dyn AccountManagementClient>().expect("AM"),
                ctx,
            })
            .await
        };
        self.data.run_while(&process, work).await.expect("start")
    }
}

struct Clients {
    rg: Arc<dyn ResourceGroupApi>,
    am: Arc<dyn AccountManagementClient>,
    ctx: SecurityContext,
}

impl Clients {
    async fn create(&self, group_type: &str) -> Uuid {
        let group = CreateGroupRequest::new(group_type, group_type);
        let created = self.rg.create_group(&self.ctx, group).await;
        created.expect("create").id
    }

    async fn add(&self, group: Uuid, user: Uuid) -> Result<(), CanonicalError> {
        let user = user.to_string();
        let added = self
            .rg
            .add_membership(&self.ctx, group, USER_RESOURCE_TYPE, &user);
        added.await.map(drop)
    }

    async fn remove(&self, group: Uuid, user: Uuid) -> Result<(), CanonicalError> {
        let user = user.to_string();
        let removed = self
            .rg
            .remove_membership(&self.ctx, group, USER_RESOURCE_TYPE, &user);
        removed.await
    }

    /// The users in any group, in order.
    async fn members(&self) -> Vec<(Uuid, String)> {
        let links = self
            .rg
            .list_memberships(&self.ctx, &ODataQuery::new())
            .await;
        let links = links.expect("list").items.into_iter();
        let mut links: Vec<_> = links
            .map(|link| (link.group_id, link.resource_id))
            .collect();
        links.sort_unstable();
        links
    }
}

#[track_caller]
fn assert_sent_to_the_native_groups(added: Result<(), CanonicalError>) {
    let err = added.expect_err("it is refused");
    assert_eq!(err.status_code(), 403, "{err:?}");
    let CanonicalError::PermissionDenied { ctx, .. } = &err else {
        panic!("expected PermissionDenied, got {err:?}");
    };
    assert_eq!(ctx.reason, "NATIVE_USER_GROUPS_ENABLED");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nobody_joins_an_old_user_group_while_the_native_ones_are_on() {
    let deployment = Deployment::new().await;
    let user = Uuid::new_v4();

    let groups = deployment
        .run(true, async |clients| {
            let mut groups = Vec::new();
            for group_type in TYPES {
                groups.push(clients.create(group_type).await);
            }
            let [old, derived, other] = groups[..] else {
                unreachable!("one group of each type")
            };
            for group in [old, derived] {
                assert_sent_to_the_native_groups(clients.add(group, user).await);
            }
            clients.add(other, user).await.expect("another type");
            assert_eq!(clients.members().await, [(other, user.to_string())]);
            groups
        })
        .await;

    deployment
        .run(false, async |clients| {
            for group in &groups[..2] {
                let added = clients.add(*group, user).await;
                added.expect("the groups of Resource Group are the source");
            }
            assert_eq!(clients.members().await.len(), 3);
        })
        .await;
}

/// Whoever is in an old group from before can leave it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_user_groups_can_be_emptied_and_deleted_while_the_native_ones_are_on() {
    let deployment = Deployment::new().await;
    let tenant = deployment.tenant;
    let (one, two) = (deployment.idp.user(tenant), deployment.idp.user(tenant));
    let groups = deployment
        .run(false, async |clients| {
            let mut groups = Vec::new();
            for _ in 0..2 {
                let group = clients.create(USER_GROUP_RG_TYPE_CODE).await;
                for user in [one, two] {
                    clients.add(group, user).await.expect("add");
                }
                groups.push(group);
            }
            groups
        })
        .await;

    deployment
        .run(true, async |clients| {
            clients.remove(groups[0], one).await.expect("remove");
            let left = clients.members().await;
            assert_eq!(left.len(), 3);

            // AM removes a deleted user from the groups in Resource Group.
            let deleted = clients.am.delete_user(&clients.ctx, tenant, two).await;
            deleted.expect("delete the user");
            let left = clients.members().await;
            assert_eq!(left, [(groups[1], one.to_string())]);

            let (rg, ctx) = (&clients.rg, &clients.ctx);
            rg.delete_group_cascade(ctx, groups[1])
                .await
                .expect("delete");
            assert!(clients.members().await.is_empty());
        })
        .await;
}
