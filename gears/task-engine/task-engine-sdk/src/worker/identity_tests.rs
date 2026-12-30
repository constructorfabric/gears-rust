use std::sync::Arc;

use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{
    AuthNResolverApi, ClientCredentialsConfig, RejectionReason, ServiceCredentials,
    WireSecurityContext,
};
use uuid::Uuid;

use super::WorkerIdentity;
use crate::error::TaskEngineError;

fn signed_in_with(resolver: &Arc<MockAuthNResolver>) -> ServiceCredentials {
    let resolver = Arc::clone(resolver) as Arc<dyn AuthNResolverApi>;
    let config = ClientCredentialsConfig::new("worker", "s3cret".to_owned());
    ServiceCredentials::new(resolver, &config).expect("valid credentials")
}

fn issues(resolver: &MockAuthNResolver, subject: u128, token: &str) {
    let identity = WireSecurityContext::new(
        Uuid::from_u128(subject),
        Uuid::from_u128(8),
        vec!["*".to_owned()],
    );
    resolver.exchange_returns(Ok(MockAuthNResolver::issued(identity, token.to_owned())));
}

#[tokio::test]
async fn a_worker_acts_as_the_subject_of_its_client() {
    let resolver = Arc::new(MockAuthNResolver::new());
    issues(&resolver, 7, "first");
    let identity = signed_in_with(&resolver);
    let ctx = identity.context().await.expect("signed in");
    assert_eq!(ctx.subject_id(), Uuid::from_u128(7));
    assert_eq!(ctx.subject_tenant_id(), Uuid::from_u128(8));
    assert!(ctx.bearer_token().is_some());

    // A token that was refused is replaced with a new one.
    issues(&resolver, 7, "second");
    assert!(identity.renewed(&ctx).await.is_some());
    // The leases belong to the first subject: another one does not help.
    issues(&resolver, 9, "third");
    assert!(identity.renewed(&ctx).await.is_none());
}

#[tokio::test]
async fn a_worker_that_cannot_sign_in_tries_again_later() {
    let resolver = Arc::new(MockAuthNResolver::new());
    resolver.exchange_returns(Ok(MockAuthNResolver::credentials_rejected(
        RejectionReason::Invalid,
    )));
    let error = signed_in_with(&resolver)
        .context()
        .await
        .expect_err("refused");
    assert!(
        matches!(error, TaskEngineError::ServiceUnavailable { .. }),
        "{error:?}"
    );
}
