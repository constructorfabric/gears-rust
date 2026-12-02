#![allow(clippy::unwrap_used, clippy::expect_used)]
mod common;

use std::sync::{Arc, Mutex};

use github_mirror::domain::error::DomainError;
use github_mirror::domain::ports::github::{
    ForceMode, GithubPort, GithubPortFactory, GithubTokenSecret,
};
use toolkit_security::SecurityContext;
use uuid::Uuid;

#[derive(Default)]
struct RecordingFactory {
    asked: Mutex<Vec<GithubTokenSecret>>,
}

#[async_trait::async_trait]
impl GithubPortFactory for RecordingFactory {
    async fn with_token_secret(
        &self,
        _ctx: &SecurityContext,
        secret: &GithubTokenSecret,
    ) -> Result<Arc<dyn GithubPort>, DomainError> {
        self.asked.lock().unwrap().push(secret.clone());
        Ok(Arc::new(common::FakeGithub {
            result: Some(common::fetched_repository()),
        }))
    }
}

async fn service_with(
    enforcer: authz_resolver_sdk::PolicyEnforcer,
) -> (Arc<common::ConcreteService>, Arc<RecordingFactory>) {
    let db = common::inmem_db().await;
    let svc = common::service_with_enforcer(
        db,
        "https://api.github.com",
        Arc::new(common::FakeGithub {
            result: Some(common::fetched_repository()),
        }),
        enforcer,
    );
    let factory = Arc::new(RecordingFactory::default());
    let svc = Arc::try_unwrap(svc)
        .ok()
        .expect("fresh service")
        .with_github_factory(factory.clone());
    (Arc::new(svc), factory)
}

fn secret_of(tenant_id: Uuid) -> GithubTokenSecret {
    GithubTokenSecret {
        tenant_id,
        key: "github-token".to_owned(),
    }
}

#[tokio::test]
async fn control_own_secret_is_accepted() {
    let tenant_b = Uuid::new_v4();
    let ctx = common::caller_in(tenant_b);
    let (svc, factory) = service_with(common::enforcer()).await;
    let mut pump = common::SyncPump::take(&svc).await;
    svc.rate_limit(&ctx, Some(&secret_of(tenant_b)))
        .await
        .expect("own rate_limit");
    svc.enqueue_sync_with_token_secret(
        &ctx,
        "rust-lang",
        "rust",
        None,
        ForceMode::default(),
        None,
        Some(secret_of(tenant_b)),
    )
    .await
    .expect("own secret must be accepted");
    assert_eq!(pump.drain(&svc).await, 1);
    let asked = factory.asked.lock().unwrap().clone();
    assert!(!asked.is_empty());
    assert!(asked.iter().all(|s| s.tenant_id == tenant_b));
}

#[tokio::test]
async fn control_deny_all_refuses_foreign_secret() {
    let (tenant_a, tenant_b) = (Uuid::new_v4(), Uuid::new_v4());
    let ctx = common::caller_in(tenant_b);
    let (svc, factory) = service_with(common::deny_enforcer()).await;
    assert!(
        svc.rate_limit(&ctx, Some(&secret_of(tenant_a)))
            .await
            .is_err()
    );
    assert!(
        svc.enqueue_sync_with_token_secret(
            &ctx,
            "rust-lang",
            "rust",
            None,
            ForceMode::default(),
            None,
            Some(secret_of(tenant_a)),
        )
        .await
        .is_err()
    );
    assert!(factory.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_sync_must_not_name_another_tenants_token_secret() {
    let (tenant_a, tenant_b) = (Uuid::new_v4(), Uuid::new_v4());
    let ctx = common::caller_in(tenant_b);
    let (svc, factory) = service_with(common::enforcer()).await;
    let mut pump = common::SyncPump::take(&svc).await;

    let rate = svc.rate_limit(&ctx, Some(&secret_of(tenant_a))).await;
    let queued = svc
        .enqueue_sync_with_token_secret(
            &ctx,
            "rust-lang",
            "rust",
            None,
            ForceMode::default(),
            None,
            Some(secret_of(tenant_a)),
        )
        .await;
    let ran = pump.drain(&svc).await;
    let asked: Vec<_> = factory.asked.lock().unwrap().clone();
    assert!(
        matches!(rate, Err(DomainError::Forbidden(_))) && queued.is_err() && asked.is_empty(),
        "tenant B named tenant A's secret: rate_limit ok={}, sync queued ok={}, jobs run={ran}, \
         factory asked for {:?}",
        rate.is_ok(),
        queued.is_ok(),
        asked
            .iter()
            .map(|s| s.tenant_id == tenant_a)
            .collect::<Vec<_>>(),
    );
}
