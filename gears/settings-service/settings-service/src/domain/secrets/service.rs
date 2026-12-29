//! The machine-only plaintext path.
//!
//! Reached through the SDK reader and nowhere else. The caller is authorized
//! for the one setting the handle names before the store is asked anything,
//! the plaintext is fetched for the row that won the resolution — or, when no
//! row holding a reference won, is the declaration's empty default, an
//! ordinary value the store is not asked for — and one `secret_use` record is
//! stored per resolution with the value masked. Nothing
//! here is cached: the effective cache keeps holding the reference only.

use std::sync::Arc;
use toolkit_macros::domain_model;

use secrecy::SecretString;
use settings_service_sdk::gts::VALUE_SCHEMA;
use settings_service_sdk::{EffectiveSource, SecretHandle, SettingKey};
use toolkit_db::secure::DBRunner;
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use crate::audit::{ActorTenant, AuditOperation, AuditRecord, AuditSink, AuditValue};
use crate::domain::access::AccessRepository;
use crate::domain::declaration::DeclarationRepository;
use crate::domain::error::DomainError;
use crate::domain::metric_labels::SecretUseResult;
use crate::domain::ports::{
    ChangePublisher, SecretManager, SecretResolveGate, SecurityMetrics, ValueEvent,
};
use crate::domain::resolution::{ScopeTarget, ValueResolver};
use crate::domain::secrets::{decode_handle, default_plaintext};
use crate::domain::validation::TypeReader;
use crate::domain::value::ValueRepository;
use crate::field;

/// Resolves a [`SecretHandle`] to plaintext for an authorized machine caller.
// @cpt-dod:cpt-cf-settings-service-dod-secret-values-machine-path:p1
#[domain_model]
pub struct SecretResolver<D, V, A, S> {
    resolver: Arc<ValueResolver<D, V, A>>,
    secrets: Arc<dyn SecretManager>,
    gate: Arc<dyn SecretResolveGate>,
    sink: S,
    metrics: Arc<dyn SecurityMetrics>,
    publisher: Option<Arc<dyn ChangePublisher>>,
}

impl<D, V, A, S> SecretResolver<D, V, A, S>
where
    D: DeclarationRepository,
    V: ValueRepository,
    A: AccessRepository,
    S: AuditSink,
{
    /// Assemble the path over the resolver, the Secret Manager, the
    /// per-setting gate, the audit sink and the port the secret uses are
    /// counted on.
    pub fn new(
        resolver: Arc<ValueResolver<D, V, A>>,
        secrets: Arc<dyn SecretManager>,
        gate: Arc<dyn SecretResolveGate>,
        sink: S,
        metrics: Arc<dyn SecurityMetrics>,
    ) -> Self {
        Self {
            resolver,
            secrets,
            gate,
            sink,
            metrics,
            publisher: None,
        }
    }

    /// Announce each resolution as an `secret_used` domain event through
    /// `publisher`, after its audit record is stored. Without one a resolution
    /// is only recorded.
    #[must_use]
    pub fn with_publisher(mut self, publisher: Arc<dyn ChangePublisher>) -> Self {
        self.publisher = Some(publisher);
        self
    }

    /// The plaintext behind `handle`, for `ctx`.
    ///
    /// # Errors
    /// [`DomainError::Validation`] for a malformed handle or one naming a
    /// setting that is not secret-classified; [`DomainError::NotFound`] on the
    /// declaration when none exists, and on the value when the winning row's
    /// reference names no entry in the store or the winning row holds no
    /// reference and is not the declaration's default;
    /// [`DomainError::Retired`]; [`DomainError::Unauthorized`] when the caller
    /// may not read that setting; [`DomainError::Unavailable`] when
    /// the store or the audit store cannot answer.
    pub async fn resolve<C: DBRunner>(
        &self,
        conn: &C,
        ctx: &SecurityContext,
        handle: &SecretHandle,
    ) -> Result<SecretString, DomainError> {
        // @cpt-begin:cpt-cf-settings-service-flow-secret-values-resolve:p1:inst-sv-resolve-2
        let claims = decode_handle(handle)?;
        // @cpt-end:cpt-cf-settings-service-flow-secret-values-resolve:p1:inst-sv-resolve-2
        // @cpt-begin:cpt-cf-settings-service-flow-secret-values-resolve:p1:inst-sv-resolve-3
        // @cpt-begin:cpt-cf-settings-service-algo-secret-values-handle:p1:inst-sv-handle-3
        // Resolved again, now: the handle asked for a scope, and whatever wins
        // there at this moment is what the caller gets. The handle carries no
        // reference, so the resolution is the freshness form of the read: the
        // store's answer, whatever this replica's cache still serves, because
        // a rotation's invalidation may not have reached it yet.
        let key = SettingKey::parse(&claims.key).map_err(|_| DomainError::Validation {
            field: "handle".to_owned(),
            code: field::SECRET_HANDLE_MALFORMED,
            message: "the secret handle names no valid setting key".to_owned(),
        })?;
        let target = ScopeTarget::parse(&claims.scope)?;
        let effective = self
            .resolver
            .resolve_fresh(TypeReader::Caller(ctx), conn, &key, target)
            .await?;
        if effective.data_classification != "secret" {
            return Err(DomainError::Validation {
                field: "handle".to_owned(),
                code: field::NOT_A_SECRET,
                message: "the handle names a setting that is not secret-classified".to_owned(),
            });
        }
        // @cpt-end:cpt-cf-settings-service-algo-secret-values-handle:p1:inst-sv-handle-3
        // @cpt-end:cpt-cf-settings-service-flow-secret-values-resolve:p1:inst-sv-resolve-3
        // @cpt-begin:cpt-cf-settings-service-flow-secret-values-resolve:p1:inst-sv-resolve-4
        // Before the store is asked anything, and whether or not a credential
        // exists: a caller without the grant learns nothing either way.
        if let Err(refusal) = self.gate.may_resolve(ctx, effective.declaration_id).await {
            // The gate's refusal — a deny or an undecidable decision, both
            // `Unauthorized` by the gate (`inst-sv-resolve-4`) — counts
            // `denied`; the authorization counter beside it tells the reasons
            // apart. Any other outcome counts nothing.
            if matches!(refusal, DomainError::Unauthorized { .. }) {
                self.count_use(SecretUseResult::Denied);
            }
            return Err(refusal);
        }
        // @cpt-end:cpt-cf-settings-service-flow-secret-values-resolve:p1:inst-sv-resolve-4
        // @cpt-begin:cpt-cf-settings-service-flow-secret-values-resolve:p1:inst-sv-resolve-5
        // No row holding a reference won: the scope resolves to the
        // declaration's empty default, which is an ordinary value. It is handed
        // out as `default_plaintext` gives it — the empty text for a placeholder —
        // the one rule the expected hash of an activation state is also taken
        // over, and the store is asked nothing. A winning row that holds a value of its own
        // rather than a reference is not the default and names nothing in the
        // store: there is nothing to hand out for it.
        let secret_ref = match (effective.secret_backed, effective.value.as_str()) {
            (true, Some(secret_ref)) => Some(secret_ref),
            _ if effective.source == EffectiveSource::SchemaDefault => None,
            _ => {
                return Err(DomainError::NotFound {
                    resource: VALUE_SCHEMA,
                });
            }
        };
        // @cpt-end:cpt-cf-settings-service-flow-secret-values-resolve:p1:inst-sv-resolve-5
        // @cpt-begin:cpt-cf-settings-service-flow-secret-values-resolve:p1:inst-sv-resolve-6
        let plaintext = match secret_ref {
            None => default_plaintext(&effective.value),
            Some(secret_ref) => {
                // The entry lives in the tenant whose row won, which for an
                // inherited value is an ancestor of the requested scope.
                let root = self.resolver.root_tenant().await?;
                let source_tenant = match &effective.source_scope {
                    Some(scope) => ScopeTarget::parse(scope)?.tenant_id(root),
                    None => effective.tenant_id,
                };
                self.secrets
                    .resolve_plaintext(&effective.key, source_tenant, secret_ref)
                    .await?
            }
        };
        // @cpt-end:cpt-cf-settings-service-flow-secret-values-resolve:p1:inst-sv-resolve-6
        // @cpt-begin:cpt-cf-settings-service-flow-secret-values-resolve:p1:inst-sv-resolve-7
        // One record per resolution, the value masked, before any plaintext
        // leaves: a resolution that cannot be recorded does not happen. The
        // default's value is resolved and recorded like any other, so the
        // record does not tell the two apart.
        let request_id = Uuid::new_v4().to_string();
        let record = AuditRecord::new(
            effective.key.as_str(),
            Some(effective.tenant_id),
            ctx.subject_id().to_string(),
            ActorTenant::of(ctx.subject_tenant_id()),
            AuditOperation::SecretUse,
            request_id.clone(),
        )
        .by_module()
        .with_post_image(AuditValue::Masked);
        self.sink
            .append(conn, &AccessScope::allow_all(), record)
            .await?;
        // @cpt-end:cpt-cf-settings-service-flow-secret-values-resolve:p1:inst-sv-resolve-7
        self.count_use(SecretUseResult::Allowed);
        // Announced after the record, best-effort: the record is what a
        // resolution cannot happen without, the event never holds it back.
        if let Some(publisher) = &self.publisher {
            publisher
                .publish(ValueEvent::SecretUsed {
                    key: effective.key.as_str().to_owned(),
                    tenant_id: effective.tenant_id,
                    resolving_service: ctx.subject_id().to_string(),
                    request_id,
                })
                .await;
        }
        // @cpt-begin:cpt-cf-settings-service-flow-secret-values-resolve:p1:inst-sv-resolve-8
        Ok(plaintext)
        // @cpt-end:cpt-cf-settings-service-flow-secret-values-resolve:p1:inst-sv-resolve-8
    }
}

impl<D, V, A, S> SecretResolver<D, V, A, S> {
    /// Count one machine secret use by `result`: `allowed` once the plaintext
    /// is about to be returned, `denied` when the gate refused.
    fn count_use(&self, result: SecretUseResult) {
        // @cpt-begin:cpt-cf-settings-service-flow-secret-values-resolve:p1:inst-sv-resolve-9
        self.metrics.secret_use(result);
        // @cpt-end:cpt-cf-settings-service-flow-secret-values-resolve:p1:inst-sv-resolve-9
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
