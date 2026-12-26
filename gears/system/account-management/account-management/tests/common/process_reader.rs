//! Complete facts from a whole process, on `SQLite` and on Postgres.
//! See `process.rs` for why it is no part of `common`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use account_management_sdk::quota::USER_GROUP_MEMBERSHIPS;
use account_management_sdk::{AccountManagementClient, USER_RESOURCE_TYPE};
use async_trait::async_trait;
use authz_resolver_sdk::models::{
    EvaluationRequest, EvaluationResponse, EvaluationResponseContext,
};
use authz_resolver_sdk::{AuthZResolverApi, EvaluationBatchRequest, EvaluationBatchResponse};
use identity_resolver_sdk::IdentityResolverApi;
use identity_resolver_sdk::UserGroupState::{Absent, Active};
use resource_group_sdk::{CreateGroupRequest, ResourceGroupApi};
use serde_json::json;
use toolkit::ClientHub;
use toolkit_canonical_errors::CanonicalError;
use toolkit_gts::gts_id;
use toolkit_security::PlatformSecurityContext;
use uuid::Uuid;

use crate::common::driver_log::{listen, logged};
use crate::common::grant_authority::TestGrantAuthority;
use crate::common::groups::{Granted, insert_groups, whole_tenant};
use crate::common::membership::TestIdp;
use crate::common::resolver::{groups_of, state_of};
use crate::common::{Harness, ctx_for, seed_root};
use crate::process::{Data, Process, SilentResourceGroup};

/// One test per scenario. `$setup` is a function that returns empty databases
/// and whatever must live as long as they.
macro_rules! process_reader_scenarios {
    ($setup:path) => {
        process_reader_scenarios! { $setup =>
            a_maximum_below_what_a_user_has_only_refuses_another_group
            neither_the_policy_nor_resource_group_is_asked
        }
    };
    ($setup:path => $($scenario:ident)+) => {
        $(
            #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
            async fn $scenario() {
                let (data, _database) = $setup().await;
                crate::process_reader::$scenario(data).await;
            }
        )+
    };
}

fn resolver(hub: &ClientHub) -> Arc<dyn IdentityResolverApi> {
    let resolver = hub.get::<dyn IdentityResolverApi>();
    resolver.expect("the Identity Resolver has registered itself")
}

/// Whoever lowers the maximum takes no group from anybody, and stops no gear.
pub async fn a_maximum_below_what_a_user_has_only_refuses_another_group(data: Data) {
    let idp = Arc::new(TestIdp::default());
    let with_maximum = |max: u32| Process {
        user_groups: json!({ "enabled": true, "max_groups_per_user": max }),
        idp: Some(Arc::clone(&idp) as _),
        ..Process::without_authority("disabled")
    };
    data.run(&with_maximum(3)).await.expect("start");
    let tenant = Uuid::new_v4();
    let user = idp.user(tenant);
    let seed = async |am: &Harness| {
        seed_root(am, tenant).await;
        let another = insert_groups(&am.provider, tenant, 1, &[]).await[0];
        (
            insert_groups(&am.provider, tenant, 3, &[user]).await,
            another,
        )
    };
    let (groups, another) = data.in_am(seed).await;

    let ask = async |hub: &ClientHub| {
        let am = hub.get::<dyn AccountManagementClient>().expect("AM");
        let (ctx, key) = (ctx_for(tenant), "key".to_owned());
        let added = am.add_user_group_member(&ctx, tenant, another, user, key);
        let added = added.await;
        (added, groups_of(&*resolver(hub), tenant, user).await)
    };
    let started = data.run_while(&with_maximum(2), ask).await;

    let (added, read) = started.expect("a lower maximum stops nothing");
    let err = added.expect_err("three groups are more than two");
    assert_eq!(err.status_code(), 429, "{err:?}");
    assert!(
        format!("{err:?}").contains(USER_GROUP_MEMBERSHIPS),
        "{err:?}"
    );
    assert_eq!(read.expect("the groups"), groups);
}

/// Refuses everything and counts the questions.
#[derive(Default)]
struct Refusing(AtomicUsize);

#[async_trait]
impl AuthZResolverApi for Refusing {
    async fn evaluate(
        &self,
        _: PlatformSecurityContext,
        _: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(EvaluationResponse {
            decision: false,
            context: EvaluationResponseContext::default(),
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

/// Both groups exist in Resource Group with the same ids, and there the user is
/// in the other one. `user_groups.enabled` has its default, which is off.
pub async fn neither_the_policy_nor_resource_group_is_asked(data: Data) {
    listen();
    let (tenant, user) = (Uuid::new_v4(), Uuid::new_v4());
    let filling = Process {
        authorization: Granted::policy(vec![whole_tenant(tenant)]),
        ..Process::without_authority("disabled")
    };
    data.run(&filling).await.expect("start");
    let seed = async |am: &Harness| {
        seed_root(am, tenant).await;
        let linked = insert_groups(&am.provider, tenant, 1, &[user]).await[0];
        let other = insert_groups(&am.provider, tenant, 1, &[]).await[0];
        (linked, other)
    };
    let (linked, other) = data.in_am(seed).await;
    let fill = async |hub: &ClientHub| {
        let (rg, ctx) = (hub.get::<dyn ResourceGroupApi>(), ctx_for(tenant));
        let rg = rg.expect("Resource Group");
        for (id, name) in [(linked, "linked"), (other, "other")] {
            let code = gts_id!("cf.core.rg.group.v2~cf.core.am.user_group.v1~");
            let mut group = CreateGroupRequest::new(code, name);
            group.id = Some(id);
            rg.create_group(&ctx, group).await.expect("create");
        }
        rg.add_membership(&ctx, other, USER_RESOURCE_TYPE, &user.to_string())
            .await
            .expect("add the user in Resource Group");
    };
    data.run_while(&filling, fill).await.expect("start");

    let policy = Arc::new(Refusing::default());
    let silent = Arc::new(SilentResourceGroup::default());
    let authority = TestGrantAuthority::without_am();
    let process = Process {
        authorization: Arc::clone(&policy) as _,
        silent_rg: Some(Arc::clone(&silent)),
        ..Process::with_authority("required", Some(&authority))
    };
    // The change to `required` needs no question.
    let ask = async |hub: &ClientHub| {
        let resolver = resolver(hub);
        let asked = || (policy.0.load(Ordering::SeqCst), silent.calls());
        let before = asked();

        let (groups, log) = logged(groups_of(&*resolver, tenant, user)).await;
        assert_eq!(groups.expect("the groups"), [linked]);
        assert_eq!(log.statements().len(), 1, "{log:?}");
        for (group, expected) in [
            (linked, (Active, true)),
            (other, (Active, true)),
            (Uuid::new_v4(), (Absent, false)),
        ] {
            let (answer, log) = logged(state_of(&*resolver, tenant, group)).await;
            assert_eq!(answer.expect("an answer"), expected);
            assert_eq!(log.statements().len(), 1, "{log:?}");
        }

        assert_eq!(asked(), before, "nobody is asked");
    };
    data.run_while(&process, ask).await.expect("start");
}
