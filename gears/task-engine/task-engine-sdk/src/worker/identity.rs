//! Who a worker acts as.
//!
//! A worker in the process of the engine acts as one fixed
//! [`SecurityContext`]. A worker in a process of its own shows a bearer
//! token with every call, and a token ends long before the worker does. So
//! the runtime asks its [`WorkerIdentity`] for the context of every call,
//! and for another one when the engine refuses the token.

use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use toolkit_security::SecurityContext;

use crate::api::TaskEngineApi;
use crate::error::TaskEngineError;

/// Gives a worker the context of its calls.
///
/// A [`SecurityContext`] is an identity that never changes: right for a
/// worker beside the engine, and for a token that outlives the worker.
/// With the feature `service-credentials`, the `ServiceCredentials` of the
/// `AuthN` resolver SDK are an identity that keeps its token fresh.
#[async_trait]
pub trait WorkerIdentity: Send + Sync + 'static {
    /// The context of the next call. It is asked for before every call, so
    /// an implementation that signs in keeps its token.
    ///
    /// # Errors
    ///
    /// The worker cannot sign in now. The runtime treats it as a call that
    /// failed for a reason that may pass.
    async fn context(&self) -> Result<SecurityContext, TaskEngineError>;

    /// A context to use instead of `rejected`, whose token the engine
    /// refused; `None` when there is no other.
    ///
    /// It must name the same subject and tenant: the leases of the worker
    /// belong to them.
    async fn renewed(&self, rejected: &SecurityContext) -> Option<SecurityContext> {
        let _ = rejected;
        None
    }
}

#[async_trait]
impl WorkerIdentity for SecurityContext {
    async fn context(&self) -> Result<SecurityContext, TaskEngineError> {
        Ok(self.clone())
    }
}

#[cfg(feature = "service-credentials")]
#[async_trait]
impl WorkerIdentity for authn_resolver_sdk::ServiceCredentials {
    async fn context(&self) -> Result<SecurityContext, TaskEngineError> {
        self.security_context().await.map_err(|error| {
            tracing::warn!(%error, "the worker could not sign in");
            TaskEngineError::service_unavailable()
                .with_detail("the worker could not sign in")
                .create()
        })
    }

    async fn renewed(&self, rejected: &SecurityContext) -> Option<SecurityContext> {
        let renewed = match self.refreshed_security_context(rejected).await {
            Ok(renewed) => renewed,
            Err(error) => {
                tracing::warn!(%error, "the engine refused the token of the worker, and there is no other");
                return None;
            }
        };
        let same = renewed.subject_id() == rejected.subject_id()
            && renewed.subject_tenant_id() == rejected.subject_tenant_id();
        if !same {
            tracing::error!("the new token of the worker names another subject; it is not used");
        }
        same.then_some(renewed)
    }
}

/// The engine and the identity the worker calls it with.
#[derive(Clone)]
pub(super) struct Caller {
    api: Arc<dyn TaskEngineApi>,
    identity: Arc<dyn WorkerIdentity>,
}

impl Caller {
    pub(super) fn new(api: Arc<dyn TaskEngineApi>, identity: Arc<dyn WorkerIdentity>) -> Self {
        Self { api, identity }
    }

    /// The engine.
    pub(super) fn api(&self) -> &dyn TaskEngineApi {
        &*self.api
    }

    /// The context of a call the handler makes itself.
    pub(super) async fn context(&self) -> Result<SecurityContext, TaskEngineError> {
        self.identity.context().await
    }

    /// Makes one call. A call whose token the engine refused did nothing,
    /// so it is made once more with a new token.
    pub(super) async fn call<T, F>(
        &self,
        call: impl Fn(SecurityContext) -> F,
    ) -> Result<T, TaskEngineError>
    where
        F: Future<Output = Result<T, TaskEngineError>>,
    {
        let ctx = self.identity.context().await?;
        let refused = match call(ctx.clone()).await {
            Err(error @ TaskEngineError::Unauthenticated { .. }) => error,
            other => return other,
        };
        match self.identity.renewed(&ctx).await {
            Some(renewed) => call(renewed).await,
            None => Err(refused),
        }
    }
}

#[cfg(test)]
#[cfg(feature = "service-credentials")]
#[path = "identity_tests.rs"]
mod identity_tests;
